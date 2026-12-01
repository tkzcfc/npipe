use crate::net::session_delegate::SessionDelegate;
use crate::net::{net_session, udp_session, udp_socket, SendMessageFuncType, WriterMessage};
use crate::proxy::common::{InputSenderType, SessionCommonInfo};
use crate::proxy::crypto::get_method;
use crate::proxy::inlet::InletProxyType;
use crate::proxy::rate_limit::RateLimiter;
use crate::proxy::ProxyMessage;
use crate::proxy::{common, OutputFuncType};
use anyhow::anyhow;
use async_trait::async_trait;
use base64::prelude::*;
use bytes::Bytes;
use dashmap::DashMap;
use log::{debug, error, info, trace};
use socket2::{SockRef, TcpKeepalive};
use std::net::SocketAddr;
use std::sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpStream, UdpSocket};
use tokio::select;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::{broadcast, mpsc, Notify, OwnedSemaphorePermit, RwLock, Semaphore};
use tokio_util::sync::CancellationToken;

struct SessionInfo {
    sender: InputSenderType,
    common_info: SessionCommonInfo,
    tunnel_type: InletProxyType,
    is_tcp: bool,
}

type SessionInfoMap = Arc<DashMap<u32, SessionInfo>>;
type PendingConnections = Arc<DashMap<u32, CancellationToken>>;

/// Keep a connection cancellable until its session has been registered.
struct PendingConnection {
    connections: PendingConnections,
    session_id: u32,
    cancel: CancellationToken,
}

impl Drop for PendingConnection {
    fn drop(&mut self) {
        self.connections.remove(&self.session_id);
    }
}

const MAX_OUTLET_CONNECTIONS: usize = 1024;

pub struct Outlet {
    session_info_map: SessionInfoMap,
    pending_connections: PendingConnections,
    description: String,
    policy: Option<OutletPolicy>,
    notify_shutdown: RwLock<Option<broadcast::Sender<()>>>,
    receiver_shutdown: broadcast::Receiver<()>,
    output: mpsc::Sender<ProxyMessage>,
    input: UnboundedSender<ProxyMessage>,
    /// 当前活跃会话数，用于 stop() 等待所有会话关闭时避免 spin loop
    session_count: Arc<AtomicUsize>,
    /// 每当 session_count 降为 0 时通知 stop()
    all_sessions_closed: Arc<Notify>,
    /// 同时向外建立的连接上限
    connect_permits: Arc<Semaphore>,
    /// stop() 开始后置位，之后到达的连接请求直接拒绝，不再创建挂起连接。
    stopping: AtomicBool,
    /// stop() 等会话关闭完成后再取消，期间输出循环继续把断开通知转发给对端。
    output_done: CancellationToken,
    /// 出口读取方向的限速器
    rate_limiter: Arc<RateLimiter>,
}

/// Immutable settings used to validate connect requests at the outlet boundary.
pub struct OutletPolicy {
    tunnel_type: InletProxyType,
    endpoint: String,
    is_compressed: bool,
    encryption_method: String,
}

impl OutletPolicy {
    pub fn new(
        tunnel_type: InletProxyType,
        endpoint: String,
        is_compressed: bool,
        encryption_method: String,
    ) -> Self {
        Self {
            tunnel_type,
            endpoint,
            is_compressed,
            encryption_method,
        }
    }

    fn validate_connect(
        &self,
        tunnel_type: &InletProxyType,
        is_tcp: bool,
        is_compressed: bool,
        addr: &str,
        encryption_method: &str,
    ) -> anyhow::Result<()> {
        if self.tunnel_type.to_u8() != tunnel_type.to_u8() {
            return Err(anyhow!("tunnel type does not match configured tunnel"));
        }
        if self.is_compressed != is_compressed {
            return Err(anyhow!(
                "compression setting does not match configured tunnel"
            ));
        }
        if get_method(&self.encryption_method).to_string()
            != get_method(encryption_method).to_string()
        {
            return Err(anyhow!(
                "encryption method does not match configured tunnel"
            ));
        }

        match tunnel_type {
            InletProxyType::TCP if !is_tcp => {
                return Err(anyhow!("TCP tunnel requested as UDP"));
            }
            InletProxyType::UDP if is_tcp => {
                return Err(anyhow!("UDP tunnel requested as TCP"));
            }
            InletProxyType::HTTP if !is_tcp => {
                return Err(anyhow!("HTTP tunnel requested as UDP"));
            }
            InletProxyType::UNKNOWN => return Err(anyhow!("unknown tunnel type")),
            _ => {}
        }

        // HTTP and SOCKS intentionally select their destination per request.
        // Fixed TCP/UDP tunnels must retain the exact configured endpoint.
        if matches!(tunnel_type, InletProxyType::TCP | InletProxyType::UDP) && addr != self.endpoint
        {
            return Err(anyhow!("destination does not match configured endpoint"));
        }
        Ok(())
    }
}

impl Outlet {
    pub fn new(on_output_callback: OutputFuncType, description: String) -> Arc<Self> {
        Self::build(
            on_output_callback,
            description,
            None,
            RateLimiter::unlimited(),
        )
    }

    pub fn new_with_policy(
        on_output_callback: OutputFuncType,
        description: String,
        policy: OutletPolicy,
    ) -> Arc<Self> {
        Self::build(
            on_output_callback,
            description,
            Some(policy),
            RateLimiter::unlimited(),
        )
    }

    /// 带共享限速器创建出口；速率之后可通过限速器本身修改。
    pub fn new_with_policy_and_rate_limiter(
        on_output_callback: OutputFuncType,
        description: String,
        policy: OutletPolicy,
        rate_limiter: Arc<RateLimiter>,
    ) -> Arc<Self> {
        Self::build(on_output_callback, description, Some(policy), rate_limiter)
    }

    fn build(
        on_output_callback: OutputFuncType,
        description: String,
        policy: Option<OutletPolicy>,
        rate_limiter: Arc<RateLimiter>,
    ) -> Arc<Self> {
        let (notify_shutdown, receiver_shutdown) = broadcast::channel::<()>(1);
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let (output_tx, output_rx) = mpsc::channel::<ProxyMessage>(1000);

        let outlet = Arc::new(Self {
            session_info_map: Arc::new(DashMap::new()),
            pending_connections: Arc::new(DashMap::new()),
            description,
            policy,
            notify_shutdown: RwLock::new(Some(notify_shutdown)),
            receiver_shutdown,
            output: output_tx,
            input: input_tx,
            session_count: Arc::new(AtomicUsize::new(0)),
            all_sessions_closed: Arc::new(Notify::new()),
            connect_permits: Arc::new(Semaphore::new(MAX_OUTLET_CONNECTIONS)),
            stopping: AtomicBool::new(false),
            output_done: CancellationToken::new(),
            rate_limiter,
        });

        let outlet_cloned = outlet.clone();

        // 输出循环必须比会话活得久：停止时会话关闭产生的 O2iDisconnect 仍要转发出去，
        // 否则对端会话不会关闭，两端传输层的会话绑定也无法释放。
        let output_done = outlet.output_done.clone();
        tokio::spawn(async move {
            select! {
                _= forward_output(output_rx, on_output_callback, output_done) => {}
                _= outlet.async_receive_input(input_rx) => {}
            }
            trace!("outlet async_receive_output finish");
        });

        outlet_cloned
    }

    pub async fn input(&self, proxy_message: ProxyMessage) {
        let _ = self.input.send(proxy_message);
    }

    pub async fn stop(&self) {
        let notify_shutdown = self.notify_shutdown.write().await.take();
        if let Some(notify_shutdown) = notify_shutdown {
            // 与 I2oConnect 中“插入挂起连接后检查 stopping”配对：
            // 要么这里能看到挂起连接，要么对方能看到 stopping 并自行拒绝。
            self.stopping.store(true, Ordering::SeqCst);
            fence(Ordering::SeqCst);

            // 挂起连接尚未注册会话，不会走 on_session_close，由这里通知对端。
            let pending: Vec<u32> = self
                .pending_connections
                .iter()
                .map(|entry| {
                    entry.value().cancel();
                    *entry.key()
                })
                .collect();
            for session_id in pending {
                let _ = self
                    .output
                    .send(ProxyMessage::O2iDisconnect(session_id))
                    .await;
            }
            drop(notify_shutdown);

            // 先订阅再检查计数，避免竞态：
            // 若先 load() 得到 > 0，再调用 notified()，恰好在两者之间最后一个会话
            // 关闭并发出 notify_waiters()，通知会被丢失，导致等满 10s 超时。
            let wait = async {
                loop {
                    let notified = self.all_sessions_closed.notified(); // 先订阅
                    if self.session_count.load(Ordering::Acquire) == 0 {
                        break; // 已经全部关闭
                    }
                    notified.await; // 等通知，收到后重新检查
                }
            };

            if tokio::time::timeout(Duration::from_secs(10), wait)
                .await
                .is_err()
            {
                error!("Timeout waiting for client to stop");
            }
            self.output_done.cancel();
        }
    }

    pub fn description(&self) -> &String {
        &self.description
    }

    async fn async_receive_input(&self, mut input: UnboundedReceiver<ProxyMessage>) {
        while let Some(message) = input.recv().await {
            if let Err(err) = self.input_internal(message).await {
                error!("outlet async_receive_input error: {}", err);
            }
        }
    }

    async fn input_internal(&self, message: ProxyMessage) -> anyhow::Result<()> {
        match message {
            ProxyMessage::I2oConnect(
                session_id,
                tunnel_type,
                is_tcp,
                is_compressed,
                addr,
                encryption_method,
                encryption_key,
                client_addr,
            ) => {
                trace!(
                    "I2oConnect: session_id:{session_id}, addr:{addr}, tunnel_type:{tunnel_type}"
                );

                let tunnel_type = InletProxyType::from_u32(tunnel_type as u32);
                let validation = if matches!(&tunnel_type, InletProxyType::UNKNOWN) {
                    Err(anyhow!("unknown tunnel type"))
                } else if let Some(policy) = &self.policy {
                    policy.validate_connect(
                        &tunnel_type,
                        is_tcp,
                        is_compressed,
                        &addr,
                        &encryption_method,
                    )
                } else {
                    Ok(())
                };
                if let Err(err) = validation {
                    let _ = self
                        .output
                        .send(ProxyMessage::O2iConnect(
                            session_id,
                            false,
                            format!("invalid connection request: {err}"),
                        ))
                        .await;
                    return Ok(());
                }

                let session_info_map = self.session_info_map.clone();
                let shutdown_receiver = self.receiver_shutdown.resubscribe();
                let output = self.output.clone();
                let session_count = self.session_count.clone();
                let all_sessions_closed = self.all_sessions_closed.clone();
                let rate_limiter = self.rate_limiter.clone();
                let Some(permit) = self.connect_permits.clone().try_acquire_owned().ok() else {
                    let _ = self
                        .output
                        .send(ProxyMessage::O2iConnect(
                            session_id,
                            false,
                            "too many outbound connections".to_string(),
                        ))
                        .await;
                    return Ok(());
                };
                let cancel = CancellationToken::new();
                match self.pending_connections.entry(session_id) {
                    dashmap::mapref::entry::Entry::Vacant(entry) => {
                        entry.insert(cancel.clone());
                    }
                    dashmap::mapref::entry::Entry::Occupied(_) => {
                        return Err(anyhow!("connection already pending: {session_id}"));
                    }
                }
                let pending = PendingConnection {
                    connections: self.pending_connections.clone(),
                    session_id,
                    cancel: cancel.clone(),
                };
                fence(Ordering::SeqCst);
                if self.stopping.load(Ordering::SeqCst) {
                    // stop() 可能已经遍历过挂起连接，这里自行撤销并通知对端。
                    drop(pending);
                    drop(permit);
                    let _ = self
                        .output
                        .send(ProxyMessage::O2iDisconnect(session_id))
                        .await;
                    return Ok(());
                }
                let mut connection_shutdown = shutdown_receiver.resubscribe();
                tokio::spawn(async move {
                    let connection = Self::on_i2o_connect(
                        session_info_map,
                        session_id,
                        tunnel_type,
                        is_tcp,
                        is_compressed,
                        addr.clone(),
                        encryption_method,
                        encryption_key,
                        shutdown_receiver,
                        output.clone(),
                        session_count,
                        all_sessions_closed,
                        permit,
                        pending,
                        rate_limiter,
                    );
                    let result = select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        _ = connection_shutdown.recv() => return,
                        result = tokio::time::timeout(Duration::from_secs(30), connection) => {
                            result.unwrap_or_else(|_| Err(anyhow!("target connection timed out")))
                        }
                    };
                    if let Err(err) = result {
                        error!(
                            "Failed to connect to {}, error: {}, remote client addr {}",
                            addr, err, client_addr
                        );

                        let err_info = if is_tcp {
                            format!("target=tcp://{}, reason={}", addr, err)
                        } else {
                            format!("target=udp://{}, reason={}", addr, err)
                        };

                        let _ = output
                            .send(ProxyMessage::O2iConnect(session_id, false, err_info))
                            .await;
                    } else {
                        info!(
                            "Successfully connected to {}, remote client addr {}",
                            addr, client_addr
                        );
                    }
                });
            }
            ProxyMessage::I2oSendData(session_id, data) => {
                self.on_i2o_send_data(session_id, data).await?;
            }
            ProxyMessage::I2oSendToData(session_id, data, target_addr) => {
                self.on_i2o_send_to_data(session_id, data, target_addr)
                    .await?;
            }
            ProxyMessage::I2oDisconnect(session_id) => {
                trace!("I2oDisconnect: session_id:{session_id}");
                self.on_i2o_disconnect(session_id).await?;
            }
            ProxyMessage::I2oRecvDataResult(session_id, data_len) => {
                self.on_i2o_recv_data_result(session_id, data_len).await?;
            }
            _ => {
                return Err(anyhow!("Unknown message"));
            }
        }
        Ok(())
    }

    async fn on_i2o_send_data(&self, session_id: u32, data: Bytes) -> anyhow::Result<()> {
        // 从 DashMap 取出需要的字段后立即 drop ref，避免跨 await 持有 shard 锁
        let data_len = data.len();
        let session = self
            .session_info_map
            .get(&session_id)
            .map(|session| (session.sender.clone(), session.common_info.clone()));
        let Some((sender, common_info)) = session else {
            self.ack_send_failure(session_id, data_len).await;
            return Ok(());
        };
        let decoded = match common_info.decode_data(data) {
            Ok(decoded) => decoded,
            Err(err) => {
                self.ack_send_failure(session_id, data_len).await;
                let _ = sender.send(WriterMessage::Close);
                return Err(err);
            }
        };

        let output = self.output.clone();
        let callback: SendMessageFuncType = Box::new(move || {
            let output = output.clone();
            Box::pin(async move {
                let _ = output
                    .send(ProxyMessage::O2iSendDataResult(session_id, data_len))
                    .await;
            })
        });

        if let Err(err) = sender.send(WriterMessage::SendAndThen(decoded, callback)) {
            self.ack_send_failure(session_id, data_len).await;
            let _ = sender.send(WriterMessage::Close);
            return Err(anyhow!("failed to enqueue outbound data: {err}"));
        }
        Ok(())
    }

    async fn on_i2o_send_to_data(
        &self,
        session_id: u32,
        data: Bytes,
        target_addr: String,
    ) -> anyhow::Result<()> {
        let data_len = data.len();
        let session = self.session_info_map.get(&session_id).map(|session| {
            (
                session.sender.clone(),
                session.common_info.clone(),
                session.tunnel_type.is_socks5() && !session.is_tcp,
            )
        });
        let Some((sender, common_info, send_to_is_allowed)) = session else {
            self.ack_send_failure(session_id, data_len).await;
            return Ok(());
        };
        if !send_to_is_allowed {
            self.ack_send_failure(session_id, data_len).await;
            let _ = sender.send(WriterMessage::Close);
            return Err(anyhow!("SendTo is only allowed for SOCKS UDP sessions"));
        }
        let decoded = match common_info.decode_data(data) {
            Ok(decoded) => decoded,
            Err(err) => {
                self.ack_send_failure(session_id, data_len).await;
                let _ = sender.send(WriterMessage::Close);
                return Err(err);
            }
        };

        let target_addr = match common::parse_addr(&target_addr).await {
            Ok(target_addr) => target_addr,
            Err(err) => {
                self.ack_send_failure(session_id, data_len).await;
                let _ = sender.send(WriterMessage::Close);
                return Err(err);
            }
        };
        let output = self.output.clone();
        let callback: SendMessageFuncType = Box::new(move || {
            let output = output.clone();
            Box::pin(async move {
                let _ = output
                    .send(ProxyMessage::O2iSendDataResult(session_id, data_len))
                    .await;
            })
        });
        if let Err(err) = sender.send(WriterMessage::SendToAndThen(decoded, target_addr, callback))
        {
            self.ack_send_failure(session_id, data_len).await;
            let _ = sender.send(WriterMessage::Close);
            return Err(anyhow!("failed to enqueue UDP data: {err}"));
        }
        Ok(())
    }

    async fn ack_send_failure(&self, session_id: u32, data_len: usize) {
        if let Err(err) = self
            .output
            .send(ProxyMessage::O2iSendDataResult(session_id, data_len))
            .await
        {
            error!("failed to release flow permit for session {session_id}: {err}");
        }
    }

    async fn on_i2o_disconnect(&self, session_id: u32) -> anyhow::Result<()> {
        info!("disconnect session: {session_id}");
        if let Some(pending) = self.pending_connections.get(&session_id) {
            pending.cancel();
        }
        if let Some((_, client)) = self.session_info_map.remove(&session_id) {
            client.sender.send(WriterMessage::Close)?;
        } else {
            // Also acknowledge cancellation before the target connection exists.
            let _ = self
                .output
                .send(ProxyMessage::O2iDisconnect(session_id))
                .await;
        }
        Ok(())
    }

    async fn on_i2o_recv_data_result(
        &self,
        session_id: u32,
        data_len: usize,
    ) -> anyhow::Result<()> {
        if let Some(client) = self.session_info_map.get(&session_id) {
            client
                .common_info
                .flow_controller
                .release_read_permit(data_len);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn on_i2o_connect(
        session_info_map: SessionInfoMap,
        session_id: u32,
        tunnel_type: InletProxyType,
        is_tcp: bool,
        is_compressed: bool,
        mut addr: String,
        encryption_method: String,
        encryption_key: String,
        shutdown_receiver: broadcast::Receiver<()>,
        output: mpsc::Sender<ProxyMessage>,
        session_count: Arc<AtomicUsize>,
        all_sessions_closed: Arc<Notify>,
        connect_permit: OwnedSemaphorePermit,
        pending: PendingConnection,
        rate_limiter: Arc<RateLimiter>,
    ) -> anyhow::Result<()> {
        if session_info_map.contains_key(&session_id) {
            return Err(anyhow!("repeated connection: session_id:{session_id}"));
        }

        let encryption_method = get_method(&encryption_method);
        let encryption_key = BASE64_STANDARD.decode(encryption_key.as_bytes())?;
        let common_info =
            SessionCommonInfo::new(false, is_compressed, encryption_method, encryption_key)
                .with_rate_limiter(rate_limiter);

        let connect_with_tcp = match &tunnel_type {
            InletProxyType::UDP => false,
            InletProxyType::SOCKS5 => {
                if !is_tcp {
                    addr = String::from("");
                }
                is_tcp
            }
            _ => true,
        };

        if connect_with_tcp {
            debug!("tcp_connect: {}", addr);
            let stream = TcpStream::connect(&addr).await?;

            let ka = TcpKeepalive::new().with_time(Duration::from_secs(30));
            let sf = SockRef::from(&stream);
            sf.set_tcp_keepalive(&ka)?;

            let addr = stream.peer_addr()?;

            tokio::spawn(async move {
                net_session::run(
                    session_id,
                    addr,
                    Box::new(OutletSession::new(
                        session_info_map,
                        common_info,
                        output,
                        tunnel_type,
                        connect_with_tcp,
                        session_count,
                        all_sessions_closed,
                        connect_permit,
                        pending,
                    )),
                    shutdown_receiver,
                    stream,
                )
                .await;
                trace!("tcp client stop, peer addr: {}", addr);
            });
        } else {
            debug!("udp_connect: {}", addr);
            let any_addr = "0.0.0.0:0".parse::<SocketAddr>()?;
            let socket = UdpSocket::bind(any_addr).await?;
            udp_socket::configure(&socket);
            let socket = Arc::new(socket);

            let addr = if addr.is_empty() {
                any_addr
            } else {
                socket.connect(addr).await?;
                socket.peer_addr()?
            };

            tokio::spawn(async move {
                udp_session::run(
                    session_id,
                    addr,
                    Box::new(OutletSession::new(
                        session_info_map,
                        common_info,
                        output,
                        tunnel_type,
                        connect_with_tcp,
                        session_count,
                        all_sessions_closed,
                        connect_permit,
                        pending,
                    )),
                    None,
                    shutdown_receiver,
                    socket.clone(),
                )
                .await;
                trace!("udp client stop, peer addr: {}", addr);
            });
        }

        Ok(())
    }
}

/// 转发出口输出。`done` 取消后先排空已入队的消息再退出，避免丢失最后的断开通知。
async fn forward_output(
    mut output_rx: mpsc::Receiver<ProxyMessage>,
    on_output_callback: OutputFuncType,
    done: CancellationToken,
) {
    loop {
        select! {
            biased;
            message = output_rx.recv() => match message {
                Some(message) => on_output_callback(message).await,
                None => return,
            },
            _ = done.cancelled() => break,
        }
    }
    while let Ok(message) = output_rx.try_recv() {
        on_output_callback(message).await;
    }
}

//////////////////////////////////////////////////////////////////////////////////// OutletSession ////////////////////////////////////////////////////////////////////////////////////
struct OutletSession {
    session_info_map: SessionInfoMap,
    session_id: u32,
    common_data: SessionCommonInfo,
    output: mpsc::Sender<ProxyMessage>,
    tunnel_type: InletProxyType,
    is_tcp: bool,
    session_count: Arc<AtomicUsize>,
    all_sessions_closed: Arc<Notify>,
    _connect_permit: OwnedSemaphorePermit,
    pending: Option<PendingConnection>,
    session_registered: bool,
    session_counted: bool,
}

impl OutletSession {
    fn new(
        session_info_map: SessionInfoMap,
        common_data: SessionCommonInfo,
        output: mpsc::Sender<ProxyMessage>,
        tunnel_type: InletProxyType,
        is_tcp: bool,
        session_count: Arc<AtomicUsize>,
        all_sessions_closed: Arc<Notify>,
        connect_permit: OwnedSemaphorePermit,
        pending: PendingConnection,
    ) -> Self {
        Self {
            session_info_map,
            session_id: 0,
            common_data,
            output,
            tunnel_type,
            is_tcp,
            session_count,
            all_sessions_closed,
            _connect_permit: connect_permit,
            pending: Some(pending),
            session_registered: false,
            session_counted: false,
        }
    }
}

#[async_trait]
impl SessionDelegate for OutletSession {
    async fn on_session_start(
        &mut self,
        session_id: u32,
        addr: &SocketAddr,
        tx: UnboundedSender<WriterMessage>,
    ) -> anyhow::Result<()> {
        trace!("outlet on session({session_id}) start {addr}");
        let cancel = self
            .pending
            .as_ref()
            .expect("session starts once")
            .cancel
            .clone();
        if cancel.is_cancelled() {
            self.pending.take();
            return Err(anyhow!("target connection cancelled"));
        }
        self.session_id = session_id;
        self.session_info_map.insert(
            session_id,
            SessionInfo {
                sender: tx,
                common_info: self.common_data.clone(),
                tunnel_type: self.tunnel_type.clone(),
                is_tcp: self.is_tcp,
            },
        );
        self.session_registered = true;

        // 先发送成功通知再计数；若发送失败，计数尚未增加。
        // 提前计数会导致 session_count 永久偏高，使 stop() 等满超时。
        let result = select! {
            biased;
            _ = cancel.cancelled() => Err(anyhow!("target connection cancelled")),
            result = self.output.send(ProxyMessage::O2iConnect(session_id, true, "".to_string())) => {
                result.map_err(|err| anyhow!("on_session_start: {err}"))
            }
        };
        if let Err(err) = result {
            self.pending.take();
            self.session_info_map.remove(&session_id);
            self.session_registered = false;
            let _ = self
                .output
                .send(ProxyMessage::O2iDisconnect(session_id))
                .await;
            Err(err)
        } else {
            // 只有成功时才增加计数，与 on_session_close 的 fetch_sub 对称。
            // 先计数再移除挂起记录：stop() 遍历时要么看到挂起记录，要么看到非零计数。
            self.session_count.fetch_add(1, Ordering::AcqRel);
            self.session_counted = true;
            self.pending.take();
            Ok(())
        }
    }

    async fn on_session_close(&mut self) -> anyhow::Result<()> {
        trace!("outlet on session({}) close", self.session_id);
        if self.session_registered {
            self.session_info_map.remove(&self.session_id);
            let _ = self
                .output
                .send(ProxyMessage::O2iDisconnect(self.session_id))
                .await;
            self.session_registered = false;
        }
        if self.session_counted {
            // 原子减少计数，为 0 时通知 stop() 等待者
            let prev = self.session_count.fetch_sub(1, Ordering::AcqRel);
            self.session_counted = false;
            if prev == 1 {
                self.all_sessions_closed.notify_waiters();
            }
        }
        Ok(())
    }

    async fn on_recv_frame(&mut self, frame: Bytes) -> anyhow::Result<()> {
        self.common_data.throttle(frame.len()).await?;
        let encoded = self
            .common_data
            .encode_data_and_limiting(frame) // Bytes 直接传入，无需 to_vec()
            .await?;
        self.output
            .send(ProxyMessage::O2iRecvData(self.session_id, encoded))
            .await?;
        Ok(())
    }

    async fn on_recv_frame_from(
        &mut self,
        frame: Bytes,
        peer_addr: SocketAddr,
    ) -> anyhow::Result<()> {
        if self.tunnel_type.is_socks5() {
            self.common_data.throttle(frame.len()).await?;
            let encoded = self
                .common_data
                .encode_data_and_limiting(frame) // Bytes 直接传入，无需 to_vec()
                .await?;
            self.output
                .send(ProxyMessage::O2iRecvDataFrom(
                    self.session_id,
                    encoded,
                    peer_addr.to_string(),
                ))
                .await?;
        } else {
            self.on_recv_frame(frame).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn disconnect_cancels_a_target_before_the_connect_task_runs() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (output, mut received) = mpsc::unbounded_channel();
        let callback: OutputFuncType = Arc::new(move |message| {
            let output = output.clone();
            Box::pin(async move {
                let _ = output.send(message);
            })
        });
        let outlet = Outlet::new(callback, "cancellation test".into());
        outlet
            .input_internal(ProxyMessage::I2oConnect(
                7,
                InletProxyType::TCP as u8,
                true,
                false,
                listener.local_addr().unwrap().to_string(),
                String::new(),
                String::new(),
                "127.0.0.1:12345".into(),
            ))
            .await
            .unwrap();
        assert_eq!(outlet.pending_connections.len(), 1);
        outlet
            .input_internal(ProxyMessage::I2oDisconnect(7))
            .await
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), received.recv())
                .await
                .unwrap(),
            Some(ProxyMessage::O2iDisconnect(7))
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
        assert!(outlet.pending_connections.is_empty());
        assert!(outlet.session_info_map.is_empty());
        assert_eq!(
            outlet.connect_permits.available_permits(),
            MAX_OUTLET_CONNECTIONS
        );
        outlet.stop().await;
    }

    #[tokio::test]
    async fn cancellation_during_registration_does_not_publish_a_success_or_leak_counts() {
        let sessions = Arc::new(DashMap::new());
        let pending_connections = Arc::new(DashMap::new());
        let cancel = CancellationToken::new();
        pending_connections.insert(7, cancel.clone());
        let pending = PendingConnection {
            connections: pending_connections.clone(),
            session_id: 7,
            cancel: cancel.clone(),
        };
        let count = Arc::new(AtomicUsize::new(0));
        let permits = Arc::new(Semaphore::new(1));
        let (output, mut received) = mpsc::channel(1);
        output
            .send(ProxyMessage::O2iSendDataResult(99, 0))
            .await
            .unwrap();
        let mut session = OutletSession::new(
            sessions.clone(),
            SessionCommonInfo::from_method_name(false, false, String::new()),
            output,
            InletProxyType::TCP,
            true,
            count.clone(),
            Arc::new(Notify::new()),
            permits.clone().acquire_owned().await.unwrap(),
            pending,
        );
        let (writer, _writes) = mpsc::unbounded_channel();
        let startup = tokio::spawn(async move {
            session
                .on_session_start(7, &"127.0.0.1:12345".parse().unwrap(), writer)
                .await
        });
        tokio::task::yield_now().await;
        assert!(sessions.contains_key(&7));
        cancel.cancel();
        received.recv().await.unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(1), startup)
            .await
            .unwrap()
            .unwrap()
            .is_err());
        assert!(matches!(
            received.recv().await,
            Some(ProxyMessage::O2iDisconnect(7))
        ));
        assert!(sessions.is_empty());
        assert!(pending_connections.is_empty());
        assert_eq!(count.load(Ordering::Acquire), 0);
        assert_eq!(permits.available_permits(), 1);
    }

    fn channel_output() -> (OutputFuncType, mpsc::UnboundedReceiver<ProxyMessage>) {
        let (output, received) = mpsc::unbounded_channel();
        let callback: OutputFuncType = Arc::new(move |message| {
            let output = output.clone();
            Box::pin(async move {
                let _ = output.send(message);
            })
        });
        (callback, received)
    }

    fn tcp_connect(session_id: u32, addr: String) -> ProxyMessage {
        ProxyMessage::I2oConnect(
            session_id,
            InletProxyType::TCP as u8,
            true,
            false,
            addr,
            String::new(),
            String::new(),
            "127.0.0.1:12345".into(),
        )
    }

    async fn next_message(received: &mut mpsc::UnboundedReceiver<ProxyMessage>) -> ProxyMessage {
        tokio::time::timeout(Duration::from_secs(2), received.recv())
            .await
            .expect("outlet output timed out")
            .expect("outlet output closed")
    }

    #[tokio::test]
    async fn stop_forwards_disconnects_of_established_sessions() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (callback, mut received) = channel_output();
        let outlet = Outlet::new(callback, "stop test".into());
        outlet
            .input(tcp_connect(7, listener.local_addr().unwrap().to_string()))
            .await;
        let (_target, _) = listener.accept().await.unwrap();
        assert!(matches!(
            next_message(&mut received).await,
            ProxyMessage::O2iConnect(7, true, _)
        ));

        outlet.stop().await;

        assert!(matches!(
            next_message(&mut received).await,
            ProxyMessage::O2iDisconnect(7)
        ));
        assert!(outlet.session_info_map.is_empty());
        assert_eq!(outlet.session_count.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn stop_notifies_peers_of_pending_connections() {
        let (callback, mut received) = channel_output();
        let outlet = Outlet::new(callback, "pending stop test".into());
        let cancel = CancellationToken::new();
        outlet.pending_connections.insert(9, cancel.clone());

        outlet.stop().await;

        assert!(cancel.is_cancelled());
        assert!(matches!(
            next_message(&mut received).await,
            ProxyMessage::O2iDisconnect(9)
        ));
    }

    #[tokio::test]
    async fn connects_arriving_while_stopping_are_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (callback, mut received) = channel_output();
        let outlet = Outlet::new(callback, "stopping test".into());
        outlet.stopping.store(true, Ordering::SeqCst);

        outlet
            .input_internal(tcp_connect(11, listener.local_addr().unwrap().to_string()))
            .await
            .unwrap();

        assert!(matches!(
            next_message(&mut received).await,
            ProxyMessage::O2iDisconnect(11)
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
        assert!(outlet.pending_connections.is_empty());
        assert_eq!(
            outlet.connect_permits.available_permits(),
            MAX_OUTLET_CONNECTIONS
        );
        outlet.stop().await;
    }
}

#[cfg(test)]
mod policy_and_udp_tests {
    use super::*;
    use tokio::net::TcpListener;

    fn output_to_channel() -> (OutputFuncType, mpsc::UnboundedReceiver<ProxyMessage>) {
        let (output, received) = mpsc::unbounded_channel();
        let callback: OutputFuncType = Arc::new(move |message| {
            let output = output.clone();
            Box::pin(async move {
                let _ = output.send(message);
            })
        });
        (callback, received)
    }

    #[tokio::test]
    async fn fixed_tcp_and_udp_policy_rejects_forged_endpoints_without_allocating_sessions() {
        for (tunnel_type, is_tcp) in [(InletProxyType::TCP, true), (InletProxyType::UDP, false)] {
            let endpoint = "127.0.0.1:12345".to_string();
            let (callback, mut received) = output_to_channel();
            let outlet = Outlet::new_with_policy(
                callback,
                "fixed endpoint policy test".into(),
                OutletPolicy::new(tunnel_type.clone(), endpoint, false, "None".to_string()),
            );

            outlet
                .input_internal(ProxyMessage::I2oConnect(
                    17,
                    tunnel_type.to_u8(),
                    is_tcp,
                    false,
                    "127.0.0.1:12346".into(),
                    "None".into(),
                    BASE64_STANDARD.encode(b"None"),
                    "127.0.0.1:54321".into(),
                ))
                .await
                .unwrap();

            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(1), received.recv())
                    .await
                    .unwrap(),
                Some(ProxyMessage::O2iConnect(17, false, _))
            ));
            assert!(outlet.pending_connections.is_empty());
            assert!(outlet.session_info_map.is_empty());
            assert_eq!(outlet.session_count.load(Ordering::Acquire), 0);
            assert_eq!(
                outlet.connect_permits.available_permits(),
                MAX_OUTLET_CONNECTIONS
            );
            outlet.stop().await;
        }
    }

    #[test]
    fn dynamic_http_and_socks_targets_remain_allowed_by_policy() {
        for (tunnel_type, is_tcp) in [
            (InletProxyType::HTTP, true),
            (InletProxyType::SOCKS5, true),
            (InletProxyType::SOCKS5, false),
        ] {
            let policy = OutletPolicy::new(
                tunnel_type.clone(),
                "configured-but-dynamic.example:80".into(),
                true,
                "Xor".into(),
            );
            assert!(policy
                .validate_connect(
                    &tunnel_type,
                    is_tcp,
                    true,
                    "dynamic-target.example:443",
                    "Xor",
                )
                .is_ok());
        }
    }

    #[tokio::test]
    async fn tcp_send_to_is_rejected_and_the_live_session_is_cleaned_up() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        let (callback, mut received) = output_to_channel();
        let outlet = Outlet::new_with_policy(
            callback,
            "TCP send-to rejection test".into(),
            OutletPolicy::new(InletProxyType::TCP, endpoint.clone(), false, "None".into()),
        );

        outlet
            .input_internal(ProxyMessage::I2oConnect(
                29,
                InletProxyType::TCP.to_u8(),
                true,
                false,
                endpoint,
                "None".into(),
                BASE64_STANDARD.encode(b"None"),
                "127.0.0.1:54321".into(),
            ))
            .await
            .unwrap();
        let (_stream, _) = listener.accept().await.unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), received.recv())
                .await
                .unwrap(),
            Some(ProxyMessage::O2iConnect(29, true, _))
        ));
        assert_eq!(outlet.session_count.load(Ordering::Acquire), 1);

        let _ = outlet
            .input_internal(ProxyMessage::I2oSendToData(
                29,
                Bytes::from_static(b"must not be routed"),
                "127.0.0.1:9".into(),
            ))
            .await;
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), received.recv())
                .await
                .unwrap(),
            Some(ProxyMessage::O2iSendDataResult(29, _))
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), received.recv())
                .await
                .unwrap(),
            Some(ProxyMessage::O2iDisconnect(29))
        ));
        assert!(outlet.session_info_map.is_empty());
        assert_eq!(outlet.session_count.load(Ordering::Acquire), 0);
        assert_eq!(
            outlet.connect_permits.available_permits(),
            MAX_OUTLET_CONNECTIONS
        );
        outlet.stop().await;
    }

    #[tokio::test]
    async fn socks_udp_target_resolution_failure_closes_association_and_releases_connection_permit()
    {
        let (callback, mut received) = output_to_channel();
        let outlet = Outlet::new(callback, "SOCKS UDP DNS failure test".into());
        outlet
            .input_internal(ProxyMessage::I2oConnect(
                31,
                InletProxyType::SOCKS5.to_u8(),
                false,
                false,
                String::new(),
                "None".into(),
                BASE64_STANDARD.encode(b"None"),
                "127.0.0.1:54321".into(),
            ))
            .await
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), received.recv())
                .await
                .unwrap(),
            Some(ProxyMessage::O2iConnect(31, true, _))
        ));

        assert!(outlet
            .input_internal(ProxyMessage::I2oSendToData(
                31,
                Bytes::from_static(b"payload"),
                "%%% definitely invalid host %%%:53".into(),
            ))
            .await
            .is_err());
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), received.recv())
                .await
                .unwrap(),
            Some(ProxyMessage::O2iSendDataResult(31, 7))
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), received.recv())
                .await
                .unwrap(),
            Some(ProxyMessage::O2iDisconnect(31))
        ));
        assert!(outlet.session_info_map.is_empty());
        assert_eq!(outlet.session_count.load(Ordering::Acquire), 0);
        assert_eq!(
            outlet.connect_permits.available_permits(),
            MAX_OUTLET_CONNECTIONS
        );
        outlet.stop().await;
    }

    #[tokio::test]
    async fn send_to_failure_ack_releases_flow_permits() {
        let sender_common = SessionCommonInfo::from_method_name(false, false, "None".into());
        let ack_common = sender_common.clone();
        let (output_messages, mut received) = mpsc::unbounded_channel();
        let callback: OutputFuncType = Arc::new(move |message| {
            let sender_common = ack_common.clone();
            let output_messages = output_messages.clone();
            Box::pin(async move {
                if let ProxyMessage::O2iSendDataResult(_, data_len) = &message {
                    sender_common.flow_controller.release_read_permit(*data_len);
                }
                let _ = output_messages.send(message);
            })
        });
        let outlet = Outlet::new(callback, "SendTo permit release test".into());
        let outlet_common = SessionCommonInfo::from_method_name(false, false, "None".into());
        let (writer, mut writer_rx) = mpsc::unbounded_channel();
        outlet.session_info_map.insert(
            41,
            SessionInfo {
                sender: writer,
                common_info: outlet_common,
                tunnel_type: InletProxyType::TCP,
                is_tcp: true,
            },
        );

        let encoded = sender_common
            .encode_data_and_limiting(Bytes::from_static(b"x"))
            .await
            .unwrap();
        assert!(outlet
            .on_i2o_send_to_data(41, encoded, "127.0.0.1:53".into())
            .await
            .is_err());
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), received.recv())
                .await
                .unwrap(),
            Some(ProxyMessage::O2iSendDataResult(41, 1))
        ));
        assert!(matches!(writer_rx.recv().await, Some(WriterMessage::Close)));

        // Without the failure ACK, this request would wait forever for the one
        // permit consumed by the rejected packet.
        let refill = tokio::time::timeout(
            Duration::from_secs(1),
            sender_common.encode_data_and_limiting(Bytes::from(vec![0; 4 * 1024 * 1024])),
        )
        .await
        .expect("SendTo failure must release the flow permit")
        .unwrap();
        assert_eq!(refill.len(), 4 * 1024 * 1024);
        outlet.session_info_map.remove(&41);
        outlet.stop().await;
    }

    #[tokio::test]
    async fn send_data_enqueue_failure_ack_releases_flow_permits() {
        let sender_common = SessionCommonInfo::from_method_name(false, false, "None".into());
        let ack_common = sender_common.clone();
        let (output_messages, mut received) = mpsc::unbounded_channel();
        let callback: OutputFuncType = Arc::new(move |message| {
            let sender_common = ack_common.clone();
            let output_messages = output_messages.clone();
            Box::pin(async move {
                if let ProxyMessage::O2iSendDataResult(_, data_len) = &message {
                    sender_common.flow_controller.release_read_permit(*data_len);
                }
                let _ = output_messages.send(message);
            })
        });
        let outlet = Outlet::new(callback, "SendData enqueue permit release test".into());
        let outlet_common = SessionCommonInfo::from_method_name(false, false, "None".into());
        let (writer, writer_rx) = mpsc::unbounded_channel();
        drop(writer_rx);
        outlet.session_info_map.insert(
            42,
            SessionInfo {
                sender: writer,
                common_info: outlet_common,
                tunnel_type: InletProxyType::TCP,
                is_tcp: true,
            },
        );

        let encoded = sender_common
            .encode_data_and_limiting(Bytes::from_static(b"x"))
            .await
            .unwrap();
        assert!(outlet.on_i2o_send_data(42, encoded).await.is_err());
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), received.recv())
                .await
                .unwrap(),
            Some(ProxyMessage::O2iSendDataResult(42, 1))
        ));

        let refill = tokio::time::timeout(
            Duration::from_secs(1),
            sender_common.encode_data_and_limiting(Bytes::from(vec![0; 4 * 1024 * 1024])),
        )
        .await
        .expect("SendData enqueue failure must release the flow permit")
        .unwrap();
        assert_eq!(refill.len(), 4 * 1024 * 1024);
        outlet.session_info_map.remove(&42);
        outlet.stop().await;
    }

    #[tokio::test]
    async fn send_data_decode_failure_ack_releases_flow_permits() {
        let sender_common = SessionCommonInfo::from_method_name(false, false, "None".into());
        let ack_common = sender_common.clone();
        let (output_messages, mut received) = mpsc::unbounded_channel();
        let callback: OutputFuncType = Arc::new(move |message| {
            let sender_common = ack_common.clone();
            let output_messages = output_messages.clone();
            Box::pin(async move {
                if let ProxyMessage::O2iSendDataResult(_, data_len) = &message {
                    sender_common.flow_controller.release_read_permit(*data_len);
                }
                let _ = output_messages.send(message);
            })
        });
        let outlet = Outlet::new(callback, "SendData decode permit release test".into());
        let (writer, mut writer_rx) = mpsc::unbounded_channel();
        outlet.session_info_map.insert(
            43,
            SessionInfo {
                sender: writer,
                common_info: SessionCommonInfo::from_method_name(false, true, "None".into()),
                tunnel_type: InletProxyType::TCP,
                is_tcp: true,
            },
        );

        let encoded = sender_common
            .encode_data_and_limiting(Bytes::from_static(b"bad"))
            .await
            .unwrap();
        assert!(outlet.on_i2o_send_data(43, encoded).await.is_err());
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), received.recv())
                .await
                .unwrap(),
            Some(ProxyMessage::O2iSendDataResult(43, 3))
        ));
        assert!(matches!(writer_rx.recv().await, Some(WriterMessage::Close)));

        let refill = tokio::time::timeout(
            Duration::from_secs(1),
            sender_common.encode_data_and_limiting(Bytes::from(vec![0; 4 * 1024 * 1024])),
        )
        .await
        .expect("SendData decode failure must release the flow permit")
        .unwrap();
        assert_eq!(refill.len(), 4 * 1024 * 1024);
        outlet.session_info_map.remove(&43);
        outlet.stop().await;
    }

    #[tokio::test]
    async fn blocked_send_to_failure_ack_does_not_hold_session_map_lock() {
        let entered_callback = Arc::new(Notify::new());
        let release_callback = Arc::new(Notify::new());
        let entered = entered_callback.clone();
        let release = release_callback.clone();
        let callback: OutputFuncType = Arc::new(move |message| {
            let entered = entered.clone();
            let release = release.clone();
            Box::pin(async move {
                if matches!(message, ProxyMessage::O2iDisconnect(900)) {
                    entered.notify_one();
                    release.notified().await;
                }
            })
        });
        let outlet = Outlet::new(callback, "blocked failure ACK lock test".into());

        outlet
            .output
            .send(ProxyMessage::O2iDisconnect(900))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), entered_callback.notified())
            .await
            .expect("output callback did not block");
        // The callback is stalled, so these fill the entire bounded output queue.
        for _ in 0..1000 {
            outlet
                .output
                .send(ProxyMessage::O2iDisconnect(901))
                .await
                .unwrap();
        }

        let (writer, _writer_rx) = mpsc::unbounded_channel();
        outlet.session_info_map.insert(
            44,
            SessionInfo {
                sender: writer,
                common_info: SessionCommonInfo::from_method_name(false, false, "None".into()),
                tunnel_type: InletProxyType::TCP,
                is_tcp: true,
            },
        );
        let failure = tokio::spawn({
            let outlet = outlet.clone();
            async move {
                outlet
                    .on_i2o_send_to_data(44, Bytes::from_static(b"x"), "127.0.0.1:53".into())
                    .await
            }
        });
        let mut failure = failure;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut failure)
                .await
                .is_err(),
            "failure ACK should be blocked by the full output queue"
        );

        let sessions = outlet.session_info_map.clone();
        let mut removal = tokio::task::spawn_blocking(move || sessions.remove(&44).is_some());
        let removal_result = tokio::time::timeout(Duration::from_millis(250), &mut removal).await;
        let lock_was_available = removal_result.is_ok();

        // Always unblock the callback before asserting, so a regression does not
        // leave a blocked worker behind after the timed removal check.
        release_callback.notify_one();
        let removed = match removal_result {
            Ok(result) => result.unwrap(),
            Err(_) => tokio::time::timeout(Duration::from_secs(1), &mut removal)
                .await
                .unwrap()
                .unwrap(),
        };
        assert!(lock_was_available, "failure ACK held a DashMap session ref");
        assert!(removed);
        assert!(tokio::time::timeout(Duration::from_secs(1), failure)
            .await
            .unwrap()
            .unwrap()
            .is_err());
        outlet.stop().await;
    }
}
