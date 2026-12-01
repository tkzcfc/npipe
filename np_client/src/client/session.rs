//! 客户端会话：登录、事件循环、隧道同步与代理消息路由。

use anyhow::anyhow;
use byteorder::{BigEndian, ByteOrder};
use dashmap::DashMap;
use log::{debug, error, info, warn};
use np_base::proxy::inlet::{Inlet, InletDataEx, InletProxyType};
use np_base::proxy::outlet::{Outlet, OutletPolicy};
use np_base::proxy::rate_limit::{kib_to_bytes_per_sec, TunnelRateLimiters};
use np_base::proxy::{OutputFuncType, ProxyMessage};
use np_proto::class_def::{Tunnel, TunnelPoint};
use np_proto::client_server::{InletStatusNtf, LoginReq};
use np_proto::message_map::{self, MessageType};
use np_proto::server_client::ModifyTunnelNtf;
use np_proto::utils::message_bridge;
use np_proto::utils::message_bridge::ProxySessionKey;
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadHalf};
use tokio::select;
use tokio::sync::mpsc;

use super::io::ping_forever;
use super::transport::{ClientTransport, IncomingFrame, TaskGuard, TransportEvent};

/// 客户端会话状态：登录、隧道同步与代理消息路由。
///
/// 传输层通过 `ClientTransport<S>` 注入，使会话逻辑可测试，
/// 且不依赖具体协议（TCP/KCP/WS/QUIC）。
pub struct ClientSession<S>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    pub transport: ClientTransport<S>,
    /// 登录用户名。
    pub username: String,
    /// 登录密码。
    pub password: String,
    /// 客户端期望的最大转发连接数（上报至 LoginReq）。
    pub transport_max_connections: u32,
    /// 客户端期望的转发连接空闲超时秒数（上报至 LoginReq）。
    pub transport_idle_timeout_secs: u32,
    /// 登录成功后服务端分配的用户 ID，0 表示未登录。
    pub player_id: u32,
    /// 当前启动的代理出口集合，key 为隧道 ID。
    pub outlets: Arc<DashMap<u32, Arc<Outlet>>>,
    /// 当前启动的代理入口集合，key 为隧道 ID。
    pub inlets: Arc<DashMap<u32, Inlet>>,
    /// 实际启动配置独立于脱敏后的显示描述。
    pub inlet_configs: HashMap<u32, Tunnel>,
    /// 服务端下发的隧道快照，key 为隧道 ID。
    pub tunnels: HashMap<u32, Tunnel>,
    /// 隧道限速器，key 为隧道 ID。限速变化时原地更新，不重建入口出口。
    pub rate_limiters: HashMap<u32, TunnelRateLimiters>,
    /// 服务端是否支持接收入口状态上报（旧服务端不支持，发送会导致断线）。
    pub support_inlet_status: bool,
}

/// 登录超时时间（秒）。
const LOGIN_TIMEOUT_SECS: u64 = 30;

impl<S> ClientSession<S>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    /// 运行完整的客户端生命周期：登录 → 预热 → 事件循环 + 心跳。
    ///
    /// 先启动控制连接读取任务，使登录期间就能接收事件。
    /// 登录成功后并行预热转发路径，不阻塞主循环和心跳。
    ///
    /// 退出时会停掉控制连接读任务、空闲清理任务和全部转发路径，
    /// 避免 JoinHandle 被 drop 后任务仍阻塞在 read 上，拖住底层连接。
    pub async fn run(
        &mut self,
        reader: ReadHalf<S>,
        event_tx: mpsc::UnboundedSender<TransportEvent>,
        mut event_rx: mpsc::UnboundedReceiver<TransportEvent>,
        last_active_secs: Arc<AtomicU64>,
        last_read_secs: Arc<AtomicU64>,
        cleanup_task: tokio::task::JoinHandle<()>,
    ) -> anyhow::Result<()> {
        // 1. 启动控制连接读取任务。Guard 在 future 被取消时也会 abort。
        let mut read_guard = TaskGuard::new(tokio::spawn(super::io::read_transport_events(
            reader,
            None,
            event_tx,
            last_active_secs.clone(),
            last_read_secs.clone(),
        )));
        let mut cleanup_guard = TaskGuard::new(cleanup_task);

        // 2. 发送登录并等待回复；失败时先释放连接再返回
        if let Err(err) = self.login_with_timeout(&mut event_rx).await {
            self.teardown(&mut read_guard, &mut cleanup_guard).await;
            return Err(err);
        }

        // 3. 预热转发路径
        let warming_transport = self.transport.clone();
        let mut warmup_guard = TaskGuard::new(tokio::spawn(async move {
            warming_transport.warm_up().await;
        }));

        // 4. 主事件循环 + 心跳
        let transport = self.transport.clone();
        let mut control_read_finished = false;
        let result = select! {
            r1 = self.event_loop(&mut event_rx) => r1,
            r2 = ping_forever(transport, last_active_secs, last_read_secs) => r2,
            r3 = &mut read_guard => {
                // 读取任务退出 = 控制连接断开。输出已被取出，不能再 await 这个 JoinHandle。
                control_read_finished = true;
                match r3 {
                    Ok(inner) => inner,
                    Err(e) => Err(anyhow!("control connection read task panicked: {}", e)),
                }
            },
        };
        if control_read_finished {
            read_guard.detach();
        }
        warmup_guard.stop().await;

        // 5. 停掉后台任务、本地隧道和转发连接
        self.teardown(&mut read_guard, &mut cleanup_guard).await;
        result
    }

    /// 释放本轮会话占用的任务和连接。
    async fn teardown(
        &mut self,
        read_guard: &mut TaskGuard<anyhow::Result<()>>,
        cleanup_guard: &mut TaskGuard<()>,
    ) {
        read_guard.stop().await;
        self.transport.request_shutdown();
        cleanup_guard.join().await;
        self.sync_tunnels(&[]).await;
        self.transport.shutdown().await;
    }

    /// 发送登录请求并在超时时间内等待服务端回复。
    async fn login_with_timeout(
        &mut self,
        event_rx: &mut mpsc::UnboundedReceiver<TransportEvent>,
    ) -> anyhow::Result<()> {
        info!("sending login request");
        self.transport
            .send_control_message(
                -1,
                &MessageType::ClientServerLoginReq(LoginReq {
                    version: "0.0.0".to_string(),
                    username: self.username.clone(),
                    password: self.password.clone(),
                    transport_max_connections: self.transport_max_connections,
                    transport_idle_timeout_secs: self.transport_idle_timeout_secs,
                    transport_min_connections: self.transport.min_connections(),
                    support_transport_close: true,
                }),
            )
            .await?;

        // 等待登录响应
        let timeout_duration = Duration::from_secs(LOGIN_TIMEOUT_SECS);
        loop {
            let event = tokio::time::timeout(timeout_duration, event_rx.recv())
                .await
                .map_err(|_| anyhow!("login timeout: no reply within {}s", LOGIN_TIMEOUT_SECS))?
                .ok_or_else(|| anyhow!("control connection closed during login"))?;

            match event {
                TransportEvent::Frame(incoming) => {
                    if incoming.path_id.is_some() {
                        // 登录期间收到转发路径帧——不应发生，跳过
                        debug!("ignoring forward path frame during login");
                        continue;
                    }
                    return self.handle_login_frame(incoming).await;
                }
                TransportEvent::Closed { path_id, reason } => {
                    if path_id.is_none() {
                        return Err(anyhow!(
                            "control connection closed during login: {}",
                            reason
                        ));
                    }
                    // 转发路径在登录期间关闭——忽略
                    debug!("forward path closed during login: {}", reason);
                }
                TransportEvent::ProxyFailed { .. } => {}
            }
        }
    }

    /// 解析登录响应帧，成功则配置传输层。
    async fn handle_login_frame(&mut self, incoming: IncomingFrame) -> anyhow::Result<()> {
        let frame = incoming.frame;
        if frame.len() < 8 {
            return Err(anyhow!("login response frame too short"));
        }

        let serial: i32 = BigEndian::read_i32(&frame[0..4]);
        let msg_id: u32 = BigEndian::read_u32(&frame[4..8]);
        let message = message_map::decode_message(msg_id, &frame[8..])?;

        if serial <= 0 {
            return Err(login_rejected(format!(
                "login failed: unexpected serial={}",
                serial
            )));
        }

        match message {
            MessageType::ServerClientLoginAck(msg) => {
                info!("login successful, player_id={}", msg.player_id);
                info!(
                    "transport negotiated: max_forward_paths={}, idle_timeout_secs={}",
                    msg.transport_max_connections, msg.transport_idle_timeout_secs
                );
                self.player_id = msg.player_id;
                self.support_inlet_status = msg.support_inlet_status;
                self.transport
                    .configure_from_login(
                        msg.transport_token.clone(),
                        msg.transport_max_connections,
                        msg.transport_min_connections,
                        msg.transport_idle_timeout_secs,
                        msg.support_transport_close,
                    )
                    .await;
                self.sync_tunnels(&msg.tunnel_list).await;
                self.tunnels = msg.tunnel_list.into_iter().map(|t| (t.id, t)).collect();
                Ok(())
            }
            MessageType::GenericError(err) => Err(login_rejected(format!(
                "login failed: {} (code={})",
                err.message, err.number
            ))),
            _ => Err(login_rejected("login failed: unexpected message type")),
        }
    }

    /// 主事件循环：分发接收到的帧，处理路径关闭事件。
    async fn event_loop(
        &mut self,
        event_rx: &mut mpsc::UnboundedReceiver<TransportEvent>,
    ) -> anyhow::Result<()> {
        while let Some(event) = event_rx.recv().await {
            match event {
                TransportEvent::Frame(incoming) => {
                    self.on_recv_frame(incoming).await?;
                }
                TransportEvent::Closed { path_id, reason } => {
                    if path_id.is_none() {
                        info!("disconnected from server: {}", reason);
                        break;
                    }
                    debug!(
                        "forward path closed: path_id={:?}, reason={}",
                        path_id, reason
                    );
                    self.transport.remove_path(path_id).await;
                }
                TransportEvent::ProxyFailed { key, reason } => {
                    self.on_proxy_failed(key, &reason).await?
                }
            }
        }
        Ok(())
    }

    async fn on_proxy_failed(&self, key: ProxySessionKey, reason: &str) -> anyhow::Result<()> {
        warn!("closing proxy session {key}: {reason}");
        let Some(tunnel) = self.tunnels.get(&key.tunnel_id) else {
            return Ok(());
        };
        let remote = if tunnel.receiver == self.player_id {
            if let Some(inlet) = self.inlets.get(&key.tunnel_id) {
                inlet
                    .input(ProxyMessage::O2iDisconnect(key.session_id))
                    .await;
            }
            ProxyMessage::I2oDisconnect(key.session_id)
        } else if tunnel.sender == self.player_id {
            if let Some(outlet) = self.outlets.get(&key.tunnel_id) {
                outlet
                    .input(ProxyMessage::I2oDisconnect(key.session_id))
                    .await;
            }
            ProxyMessage::O2iDisconnect(key.session_id)
        } else {
            return Ok(());
        };
        // 数据路径已失效，使用独立控制连接通知对端关闭同一字节流。
        let message = message_bridge::proxy_message_2_pb(remote, key.tunnel_id);
        self.transport.send_control_message(0, &message).await
    }

    async fn on_recv_frame(&mut self, incoming: IncomingFrame) -> anyhow::Result<()> {
        let frame = incoming.frame;
        if frame.len() < 8 {
            return Err(anyhow!("message frame too short ({} bytes)", frame.len()));
        }

        let serial: i32 = BigEndian::read_i32(&frame[0..4]);
        let msg_id: u32 = BigEndian::read_u32(&frame[4..8]);
        let message = message_map::decode_message(msg_id, &frame[8..])?;

        self.transport
            .bind_incoming_message_path(&message, incoming.path_id);
        self.handle_message(serial, message, incoming.path_id).await
    }

    async fn handle_message(
        &mut self,
        serial: i32,
        message: MessageType,
        path_id: Option<u64>,
    ) -> anyhow::Result<()> {
        if serial > 0 {
            // 我方请求的响应
            match message {
                MessageType::ServerClientBindTransportAck(msg) => {
                    debug!(
                        "transport bound: player_id={}, connection_id={}",
                        msg.player_id, msg.connection_id
                    );
                }
                MessageType::GenericError(err) => {
                    warn!(
                        "transport response error: {} (code={})",
                        err.message, err.number
                    );
                    self.transport.remove_path(path_id).await;
                }
                _ => {}
            }
        } else if serial == 0 {
            // 服务端推送
            self.handle_push(message).await?;
        }
        Ok(())
    }

    /// 处理服务端推送消息。
    async fn handle_push(&mut self, message: MessageType) -> anyhow::Result<()> {
        match message {
            MessageType::GenericTransportClosedNtf(msg) => {
                self.transport
                    .peer_closed_path(msg.connection_id, &msg.reason)
                    .await;
            }
            MessageType::ServerClientDisconnectNtf(msg) => {
                return Err(anyhow!("server disconnected: {}", msg.reason));
            }
            MessageType::ServerClientModifyTunnelNtf(msg) => {
                self.on_modify_tunnel_ntf(msg).await;
            }
            _ => {
                if let Some((proxy_msg, tunnel_id)) = message_bridge::pb_2_proxy_message(message) {
                    if let Some(tunnel) = self.tunnels.get(&tunnel_id) {
                        let player_id = if message_bridge::is_i2o_message(&proxy_msg) {
                            tunnel.sender
                        } else {
                            tunnel.receiver
                        };
                        Self::route_proxy_message(
                            self.outlets.clone(),
                            self.inlets.clone(),
                            self.transport.clone(),
                            self.player_id,
                            player_id,
                            tunnel_id,
                            proxy_msg,
                        )
                        .await;
                    }
                }
            }
        }
        Ok(())
    }

    /// 处理隧道变更通知。
    async fn on_modify_tunnel_ntf(&mut self, msg: ModifyTunnelNtf) {
        if let Some(tunnel) = msg.tunnel {
            self.tunnels.remove(&tunnel.id);
            if msg.is_delete {
                let tunnel_list: Vec<Tunnel> = self.tunnels.values().cloned().collect();
                self.sync_tunnels(&tunnel_list).await;
                return;
            }
            let tunnel_id = tunnel.id;
            let is_my_inlet = tunnel.enabled && tunnel.receiver == self.player_id;
            let source = tunnel
                .source
                .as_ref()
                .map_or(String::new(), |x| x.addr.clone());
            let inlet_existed = self.inlets.contains_key(&tunnel_id);
            self.tunnels.insert(tunnel.id, tunnel);
            let tunnel_list: Vec<Tunnel> = self.tunnels.values().cloned().collect();
            self.sync_tunnels(&tunnel_list).await;
            // 入口配置未变化（未重建）时也重新上报一次，服务端在修改通道时会清空旧状态
            if is_my_inlet && inlet_existed {
                let running = self.inlets.get(&tunnel_id).map(|i| i.running());
                match running {
                    Some(true) => {
                        self.report_inlet_status(tunnel_id, true, String::new(), &source)
                            .await
                    }
                    Some(false) => {
                        self.report_inlet_status(tunnel_id, false, "inlet stopped".into(), &source)
                            .await
                    }
                    None => {}
                }
            }
        }
    }

    // ─── 隧道同步 ──────────────────────────────────────────────────────────────

    /// 根据隧道列表同步入口和出口。
    pub async fn sync_tunnels(&mut self, tunnels: &[Tunnel]) {
        // 更新限速器；正在运行的会话共享限速器，速率立即生效
        self.rate_limiters
            .retain(|id, _| tunnels.iter().any(|tunnel| tunnel.id == *id));
        for tunnel in tunnels {
            let bytes_per_sec = kib_to_bytes_per_sec(tunnel.bandwidth_limit);
            self.rate_limiters
                .entry(tunnel.id)
                .or_insert_with(|| TunnelRateLimiters::new(bytes_per_sec))
                .set_bytes_per_sec(bytes_per_sec);
        }

        // 收集无效的出口
        let keys_to_remove: Vec<u32> = self
            .outlets
            .iter()
            .filter(|entry| {
                let id = *entry.key();
                let outlet = entry.value();
                !tunnels.iter().any(|tunnel| {
                    id == tunnel.id
                        && tunnel.enabled
                        && tunnel.sender == self.player_id
                        && &outlet_description(tunnel) == outlet.description()
                })
            })
            .map(|entry| *entry.key())
            .collect();

        for key in keys_to_remove {
            if let Some((_, outlet)) = self.outlets.remove(&key) {
                debug!("- outlet({}) stopping", outlet.description());
                outlet.stop().await;
                debug!("- outlet({}) stopped", outlet.description());
            }
        }

        // 收集无效的入口
        let keys_to_remove: Vec<u32> = self
            .inlets
            .iter()
            .filter(|entry| {
                let id = *entry.key();
                !tunnels.iter().any(|tunnel| {
                    id == tunnel.id
                        && tunnel.enabled
                        && tunnel.receiver == self.player_id
                        && self
                            .inlet_configs
                            .get(&id)
                            .is_some_and(|config| same_inlet_config(config, tunnel))
                })
            })
            .map(|entry| *entry.key())
            .collect();

        for key in keys_to_remove {
            if let Some((_, mut inlet)) = self.inlets.remove(&key) {
                self.inlet_configs.remove(&key);
                debug!("- inlet({}) stopping", inlet.description());
                inlet.stop().await;
                debug!("- inlet({}) stopped", inlet.description());
            }
        }

        // 添加新的出口
        for tunnel in tunnels
            .iter()
            .filter(|t| t.enabled && t.sender == self.player_id)
        {
            if !self.outlets.contains_key(&tunnel.id) {
                let tunnel_type = u32::try_from(tunnel.tunnel_type)
                    .ok()
                    .map(InletProxyType::from_u32)
                    .unwrap_or(InletProxyType::UNKNOWN);
                if matches!(&tunnel_type, InletProxyType::UNKNOWN) {
                    error!("unsupported outlet tunnel type {}", tunnel.tunnel_type);
                    continue;
                }
                let this_machine = tunnel.receiver == tunnel.sender;
                let inlets = self.inlets.clone();
                let outlets = self.outlets.clone();
                let transport = self.transport.clone();
                let self_player_id = self.player_id;
                let tunnel_id = tunnel.id;
                let player_id = tunnel.receiver;

                let outlet_output: OutputFuncType = Arc::new(move |message: ProxyMessage| {
                    let inlets = inlets.clone();
                    let outlets = outlets.clone();
                    let transport = transport.clone();
                    Box::pin(async move {
                        if this_machine {
                            if let Some(inlet) = inlets.get(&tunnel_id) {
                                inlet.input(message).await;
                            } else {
                                debug!("unknown inlet({})", tunnel_id);
                            }
                        } else {
                            Self::route_proxy_message(
                                outlets,
                                inlets,
                                transport,
                                self_player_id,
                                player_id,
                                tunnel_id,
                                message,
                            )
                            .await;
                        }
                    })
                });
                let outlet_desc = outlet_description(tunnel);
                let outlet_policy = OutletPolicy::new(
                    tunnel_type,
                    tunnel
                        .endpoint
                        .as_ref()
                        .map_or(String::new(), |point| point.addr.clone()),
                    tunnel.is_compressed,
                    tunnel.encryption_method.clone(),
                );
                debug!("+ outlet({outlet_desc})");
                let rate_limiter = self.tunnel_rate_limiters(tunnel_id).outlet;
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
        }

        // 添加新的入口
        for tunnel in tunnels
            .iter()
            .filter(|t| t.enabled && t.receiver == self.player_id)
        {
            if !self.inlets.contains_key(&tunnel.id) {
                let this_machine = tunnel.receiver == tunnel.sender;
                let tunnel_id = tunnel.id;
                let inlets = self.inlets.clone();
                let outlets = self.outlets.clone();
                let transport = self.transport.clone();
                let self_player_id = self.player_id;
                let player_id = tunnel.sender;

                let source = tunnel
                    .source
                    .as_ref()
                    .map_or(String::new(), |x| x.addr.clone());
                let endpoint = tunnel
                    .endpoint
                    .as_ref()
                    .map_or(String::new(), |x| x.addr.clone());

                let inlet_output: OutputFuncType = Arc::new(move |message: ProxyMessage| {
                    let inlets = inlets.clone();
                    let outlets = outlets.clone();
                    let transport = transport.clone();
                    Box::pin(async move {
                        if this_machine {
                            if let Some(outlet) = outlets.get(&tunnel_id) {
                                outlet.input(message).await;
                            } else {
                                debug!("unknown outlet({})", tunnel_id);
                            }
                        } else {
                            Self::route_proxy_message(
                                outlets,
                                inlets,
                                transport,
                                self_player_id,
                                player_id,
                                tunnel_id,
                                message,
                            )
                            .await;
                        }
                    })
                });

                let inlet_proxy_type = InletProxyType::from_u32(tunnel.tunnel_type as u32);
                if matches!(inlet_proxy_type, InletProxyType::UNKNOWN) {
                    error!(
                        "unsupported tunnel type {} ({})",
                        tunnel.tunnel_type, source
                    );
                } else {
                    let rate_limiter = self.tunnel_rate_limiters(tunnel_id).inlet;
                    let mut inlet = Inlet::new(inlet_output, inlet_description(tunnel))
                        .with_rate_limiter(rate_limiter);
                    if let Err(err) = inlet
                        .start(
                            inlet_proxy_type,
                            source.clone(),
                            endpoint.clone(),
                            tunnel.is_compressed,
                            tunnel.encryption_method.clone(),
                            InletDataEx::new(tunnel.username.clone(), tunnel.password.clone()),
                        )
                        .await
                    {
                        error!("inlet listen failed {}: {}", source, err);
                        self.report_inlet_status(tunnel.id, false, err.to_string(), &source)
                            .await;
                    } else {
                        debug!("+ inlet({})", inlet.description());
                        self.inlets.insert(tunnel.id, inlet);
                        self.inlet_configs.insert(tunnel.id, tunnel.clone());
                        self.report_inlet_status(tunnel.id, true, String::new(), &source)
                            .await;
                    }
                }
            }
        }
    }

    fn tunnel_rate_limiters(&self, tunnel_id: u32) -> TunnelRateLimiters {
        self.rate_limiters
            .get(&tunnel_id)
            .cloned()
            .unwrap_or_else(|| TunnelRateLimiters::new(0))
    }

    /// 向服务端上报入口监听结果（仅当服务端声明支持时）。
    async fn report_inlet_status(
        &self,
        tunnel_id: u32,
        ok: bool,
        error: String,
        listen_addr: &str,
    ) {
        if !self.support_inlet_status {
            return;
        }
        let message = MessageType::ClientServerInletStatusNtf(InletStatusNtf {
            tunnel_id,
            ok,
            error,
            listen_addr: listen_addr.to_owned(),
        });
        if let Err(err) = self.transport.send_control_message(0, &message).await {
            warn!("failed to report inlet status (tunnel={tunnel_id}): {err}");
        }
    }

    // ─── 代理消息路由 ──────────────────────────────────────────────────────────

    /// 路由代理消息：本机直接投递，远端通过传输层发送。
    async fn route_proxy_message(
        outlets: Arc<DashMap<u32, Arc<Outlet>>>,
        inlets: Arc<DashMap<u32, Inlet>>,
        transport: ClientTransport<S>,
        self_player_id: u32,
        player_id: u32,
        tunnel_id: u32,
        proxy_message: ProxyMessage,
    ) {
        if self_player_id == player_id {
            // 本机路由
            if message_bridge::is_i2o_message(&proxy_message) {
                if let Some(outlet) = outlets.get(&tunnel_id) {
                    outlet.input(proxy_message).await;
                }
            } else if let Some(inlet) = inlets.get(&tunnel_id) {
                inlet.input(proxy_message).await;
            }
        } else {
            // 远端路由
            let message = message_bridge::proxy_message_2_pb(proxy_message, tunnel_id);
            if !message.is_none() {
                if let Err(e) = transport.send_proxy_message(0, &message).await {
                    warn!("failed to send proxy message (tunnel={}): {}", tunnel_id, e);
                }
            }
        }
    }
}

// ─── 辅助函数 ──────────────────────────────────────────────────────────────────

fn login_rejected(message: impl Into<String>) -> anyhow::Error {
    super::LoginRejected {
        message: message.into(),
    }
    .into()
}

fn fmt_point(point: &Option<TunnelPoint>) -> String {
    match point {
        Some(p) => p.addr.to_string(),
        None => "none".to_string(),
    }
}

/// 入口配置是否相同；限速由共享限速器原地生效，不算配置变化。
fn same_inlet_config(running: &Tunnel, tunnel: &Tunnel) -> bool {
    let mut running = running.clone();
    running.bandwidth_limit = tunnel.bandwidth_limit;
    running == *tunnel
}

fn outlet_description(tunnel: &Tunnel) -> String {
    format!(
        "tunnel#{} sender:{} receiver:{} enabled:{} type:{} endpoint:{} compressed:{} encryption:{}",
        tunnel.id,
        tunnel.sender,
        tunnel.receiver,
        tunnel.enabled,
        tunnel.tunnel_type,
        fmt_point(&tunnel.endpoint),
        tunnel.is_compressed,
        tunnel.encryption_method,
    )
}

fn fmt_tunnel_type(t: i32) -> &'static str {
    match t {
        0 => "tcp",
        1 => "udp",
        2 => "socks5",
        3 => "http",
        _ => "unknown",
    }
}

fn inlet_description(tunnel: &Tunnel) -> String {
    let custom_mapping: String = if tunnel.custom_mapping.is_empty() {
        String::new()
    } else {
        tunnel
            .custom_mapping
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ")
    };

    format!(
        "tunnel#{}[{}] {} -> {} sender:{} receiver:{} enabled:{} compressed:{} encrypt:{} auth:{} mapping:[{}]",
        tunnel.id,
        fmt_tunnel_type(tunnel.tunnel_type),
        fmt_point(&tunnel.source),
        fmt_point(&tunnel.endpoint),
        tunnel.sender,
        tunnel.receiver,
        tunnel.enabled,
        tunnel.is_compressed,
        if tunnel.encryption_method.is_empty() { "none" } else { &tunnel.encryption_method },
        !tunnel.username.is_empty() || !tunnel.password.is_empty(),
        custom_mapping,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, AsyncReadExt, DuplexStream};
    use tokio::sync::Mutex;

    fn session() -> (
        ClientSession<DuplexStream>,
        tokio::task::JoinHandle<()>,
        DuplexStream,
    ) {
        let (stream, peer) = duplex(8192);
        let (_, writer) = tokio::io::split(stream);
        let (tx, _rx) = mpsc::unbounded_channel();
        let (transport, cleanup) = ClientTransport::new(
            Arc::new(Mutex::new(writer)),
            Arc::new(|| Box::pin(async { anyhow::bail!("unexpected connect") })),
            tx,
            0,
        );
        (
            ClientSession {
                transport,
                username: String::new(),
                password: String::new(),
                transport_max_connections: 0,
                transport_idle_timeout_secs: 60,
                player_id: 1,
                outlets: Arc::new(DashMap::new()),
                inlets: Arc::new(DashMap::new()),
                inlet_configs: HashMap::new(),
                tunnels: HashMap::new(),
                rate_limiters: HashMap::new(),
                support_inlet_status: false,
            },
            cleanup,
            peer,
        )
    }

    fn tunnel() -> Tunnel {
        Tunnel {
            id: 7,
            sender: 2,
            receiver: 1,
            enabled: true,
            source: Some(TunnelPoint {
                addr: "127.0.0.1:0".into(),
                ..Default::default()
            }),
            endpoint: Some(TunnelPoint {
                addr: "127.0.0.1:80".into(),
                ..Default::default()
            }),
            username: "private-proxy-user".into(),
            password: "private-proxy-password".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn redacted_descriptions_still_restart_inlets_when_credentials_change() {
        let (mut session, cleanup, _peer) = session();
        let mut config = tunnel();
        let description = inlet_description(&config);
        assert!(!description.contains(&config.username));
        assert!(!description.contains(&config.password));
        session.sync_tunnels(&[config.clone()]).await;
        assert!(session.inlets.contains_key(&config.id));
        config.password = "changed-secret".into();
        assert_eq!(description, inlet_description(&config));
        session.sync_tunnels(&[config.clone()]).await;
        assert_eq!(session.inlet_configs.get(&config.id), Some(&config));
        session.sync_tunnels(&[]).await;
        assert!(session.inlet_configs.is_empty());
        session.transport.request_shutdown();
        cleanup.await.unwrap();
    }

    #[tokio::test]
    async fn outlet_policy_changes_recreate_the_runtime_outlet() {
        let (mut session, cleanup, _peer) = session();
        let mut config = tunnel();
        config.sender = session.player_id;
        config.receiver = 2;
        session.sync_tunnels(&[config.clone()]).await;
        let mut previous = session.outlets.get(&config.id).unwrap().clone();

        for change in 0..4 {
            match change {
                0 => config.tunnel_type = 1,
                1 => {
                    config.tunnel_type = 0;
                    config.endpoint = Some(TunnelPoint {
                        addr: "127.0.0.1:81".into(),
                        ..Default::default()
                    });
                }
                2 => config.is_compressed = !config.is_compressed,
                _ => config.encryption_method = "Xor".into(),
            }
            session.sync_tunnels(&[config.clone()]).await;
            let current = session.outlets.get(&config.id).unwrap().clone();
            assert!(!Arc::ptr_eq(&previous, &current));
            previous = current;
        }

        session.sync_tunnels(&[]).await;
        session.transport.request_shutdown();
        cleanup.await.unwrap();
    }

    #[tokio::test]
    async fn bandwidth_limit_changes_update_runtime_in_place() {
        let (mut session, cleanup, _peer) = session();
        let mut inlet_config = tunnel();
        inlet_config.bandwidth_limit = 100;
        let mut outlet_config = tunnel();
        outlet_config.id = 8;
        outlet_config.sender = session.player_id;
        outlet_config.receiver = 2;
        outlet_config.bandwidth_limit = 100;
        session
            .sync_tunnels(&[inlet_config.clone(), outlet_config.clone()])
            .await;
        let outlet = session.outlets.get(&outlet_config.id).unwrap().clone();
        let limiters = session.rate_limiters.get(&inlet_config.id).unwrap().clone();
        assert_eq!(limiters.inlet.bytes_per_sec(), 100 * 1024);

        inlet_config.bandwidth_limit = 0;
        outlet_config.bandwidth_limit = 200;
        session
            .sync_tunnels(&[inlet_config.clone(), outlet_config.clone()])
            .await;
        // 入口出口都没有重建，限速器原地更新
        assert!(Arc::ptr_eq(
            &outlet,
            &session.outlets.get(&outlet_config.id).unwrap()
        ));
        assert!(session.inlets.contains_key(&inlet_config.id));
        assert_eq!(
            session.inlet_configs.get(&inlet_config.id).unwrap().bandwidth_limit,
            100
        );
        assert_eq!(limiters.inlet.bytes_per_sec(), 0);
        assert_eq!(
            session.rate_limiters[&outlet_config.id].outlet.bytes_per_sec(),
            200 * 1024
        );

        // 其它配置变化仍然重建入口
        inlet_config.password = "changed".into();
        session.sync_tunnels(&[inlet_config.clone()]).await;
        assert_eq!(
            session.inlet_configs.get(&inlet_config.id),
            Some(&inlet_config)
        );
        assert!(!session.rate_limiters.contains_key(&outlet_config.id));

        session.sync_tunnels(&[]).await;
        assert!(session.rate_limiters.is_empty());
        session.transport.request_shutdown();
        cleanup.await.unwrap();
    }

    #[tokio::test]
    async fn failed_proxy_notifies_remote_over_control_connection() {
        let (mut session, cleanup, mut peer) = session();
        let config = tunnel();
        session.tunnels.insert(config.id, config);
        session
            .on_proxy_failed(
                ProxySessionKey {
                    tunnel_id: 7,
                    session_id: 42,
                },
                "injected failure",
            )
            .await
            .unwrap();
        let mut header = [0; 5];
        peer.read_exact(&mut header).await.unwrap();
        assert_eq!(header[0], 33);
        let len = BigEndian::read_u32(&header[1..]) as usize;
        let mut frame = vec![0; len];
        peer.read_exact(&mut frame).await.unwrap();
        let message_id = BigEndian::read_u32(&frame[4..8]);
        let message = message_map::decode_message(message_id, &frame[8..]).unwrap();
        assert!(matches!(message, MessageType::GenericI2oDisconnect(ref msg)
            if msg.tunnel_id == 7 && msg.session_id == 42));
        session.transport.request_shutdown();
        cleanup.await.unwrap();
    }
}
