use crate::net::session_delegate::SessionDelegate;
use crate::net::WriterMessage;
use crate::net::{tcp_server, udp_server, udp_socket};
use crate::proxy::common::{PeerClosed, SessionCommonInfo};
use crate::proxy::http::HttpContext;
use crate::proxy::proxy_context::{ProxyContext, ProxyContextData, UniversalProxy};
use crate::proxy::rate_limit::RateLimiter;
use crate::proxy::socks5::Socks5Context;
use crate::proxy::{common, OutputFuncType, ProxyMessage};
use anyhow::anyhow;
use async_trait::async_trait;
use bytes::Bytes;
use dashmap::DashMap;
use log::{error, trace};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::select;
use tokio::sync::mpsc::{Sender, UnboundedReceiver, UnboundedSender};
use tokio::sync::{mpsc, Mutex, Notify};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub enum InletProxyType {
    TCP,
    UDP,
    SOCKS5,
    HTTP,
    UNKNOWN,
}

impl InletProxyType {
    pub fn from_u32(value: u32) -> InletProxyType {
        match value {
            0 => InletProxyType::TCP,
            1 => InletProxyType::UDP,
            2 => InletProxyType::SOCKS5,
            3 => InletProxyType::HTTP,
            _ => InletProxyType::UNKNOWN,
        }
    }

    pub fn to_u8(&self) -> u8 {
        match self {
            InletProxyType::TCP => 0,
            InletProxyType::UDP => 1,
            InletProxyType::SOCKS5 => 2,
            InletProxyType::HTTP => 3,
            InletProxyType::UNKNOWN => 255,
        }
    }

    pub fn is_socks5(&self) -> bool {
        matches!(self, InletProxyType::SOCKS5)
    }

    pub fn is_tcp(&self) -> bool {
        matches!(self, InletProxyType::TCP)
    }
}

struct SessionInfo {
    proxy_message_tx: UnboundedSender<ProxyMessage>,
    common_info: SessionCommonInfo,
}

/// 使用 DashMap 替代 Arc<RwLock<HashMap>>:
/// - DashMap 使用分片锁 (shard-based locking)，并发读写不互斥
/// - 每次消息路由只需获取对应 shard 的锁，而非全局锁
/// - 读操作不阻塞其他 shard 的读写
type SessionInfoMap = Arc<DashMap<u32, SessionInfo>>;

pub struct Inlet {
    is_running: Arc<AtomicBool>,
    input: Option<UnboundedSender<ProxyMessage>>,
    session_info_map: SessionInfoMap,
    description: String,
    on_output_callback: OutputFuncType,
    /// stop() 等待服务停止时使用的通知, 替代 yield_now() spin loop
    stopped_notify: Arc<Notify>,
    /// 入口读取方向的限速器
    rate_limiter: Arc<RateLimiter>,
}

pub struct InletDataEx {
    pub(crate) username: String,
    pub(crate) password: String,
}

impl InletDataEx {
    pub fn new(username: String, password: String) -> Self {
        Self { username, password }
    }
}

impl Inlet {
    pub fn new(on_output_callback: OutputFuncType, description: String) -> Self {
        Self {
            is_running: Arc::new(AtomicBool::new(false)),
            session_info_map: Arc::new(DashMap::new()),
            input: None,
            description,
            on_output_callback,
            stopped_notify: Arc::new(Notify::new()),
            rate_limiter: RateLimiter::unlimited(),
        }
    }

    /// 设置共享限速器，需在 start() 之前调用；之后可通过限速器本身修改速率。
    pub fn with_rate_limiter(mut self, rate_limiter: Arc<RateLimiter>) -> Self {
        self.rate_limiter = rate_limiter;
        self
    }

    pub async fn start(
        &mut self,
        inlet_proxy_type: InletProxyType,
        listen_addr: String,
        output_addr: String,
        is_compressed: bool,
        encryption_method: String,
        data_ex: InletDataEx,
    ) -> anyhow::Result<()> {
        // 重复调用启动函数
        if self.running() {
            return Err(anyhow!("Repeated start"));
        }

        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let (output_tx, output_rx) = mpsc::channel::<ProxyMessage>(1000);

        let session_info_map = self.session_info_map.clone();
        let inlet_proxy_type_cloned = inlet_proxy_type.clone();
        let data_ex = Arc::new(data_ex);
        let rate_limiter = self.rate_limiter.clone();

        let create_session_delegate_func = Box::new(move || -> Box<dyn SessionDelegate> {
            Box::new(InletSession::new(
                inlet_proxy_type.clone(),
                output_addr.clone(),
                session_info_map.clone(),
                is_compressed,
                encryption_method.clone(),
                output_tx.clone(),
                data_ex.clone(),
                rate_limiter.clone(),
            ))
        });

        let on_output_callback = self.on_output_callback.clone();
        let session_info_map = self.session_info_map.clone();
        let is_running = self.is_running.clone();
        let stopped_notify = self.stopped_notify.clone();

        match inlet_proxy_type_cloned {
            InletProxyType::TCP | InletProxyType::SOCKS5 | InletProxyType::HTTP => {
                let listener = TcpListener::bind(&listen_addr).await?;
                self.input = Some(input_tx.clone());
                is_running.store(true, Ordering::Relaxed);

                tokio::spawn(async move {
                    let server_task = tcp_server::Builder::new(create_session_delegate_func)
                        .set_on_stream_init_callback(Arc::new(|stream: TcpStream| {
                            Box::pin(async move {
                                stream.set_nodelay(true)?;
                                Ok(stream)
                            })
                        }))
                        .build_with_listener(
                            listener,
                            Self::async_receive_input(input_rx, session_info_map),
                        );

                    select! {
                        _= server_task => {},
                        _= common::async_receive_output(output_rx, on_output_callback) => {}
                    }

                    is_running.store(false, Ordering::Relaxed);
                    stopped_notify.notify_waiters();
                });
            }
            InletProxyType::UDP => {
                let socket = UdpSocket::bind(&listen_addr).await?;
                udp_socket::configure(&socket);
                self.input = Some(input_tx.clone());
                is_running.store(true, Ordering::Relaxed);

                tokio::spawn(async move {
                    let server_task = udp_server::run_server(
                        socket,
                        create_session_delegate_func,
                        Self::async_receive_input(input_rx, session_info_map),
                    );

                    select! {
                        _= server_task => {},
                        _= common::async_receive_output(output_rx, on_output_callback) => {}
                    }

                    is_running.store(false, Ordering::Relaxed);
                    stopped_notify.notify_waiters();
                });
            }
            InletProxyType::UNKNOWN => {
                return Err(anyhow!("Unknown inlet proxy type"));
            }
        };

        Ok(())
    }

    pub async fn input(&self, proxy_message: ProxyMessage) {
        if let Some(sender) = &self.input {
            let _ = sender.send(proxy_message);
        }
    }

    pub fn running(&self) -> bool {
        self.is_running.load(Ordering::Relaxed)
    }

    pub async fn stop(&mut self) {
        self.input.take();
        // 必须先订阅再检查 running()，否则存在竞态：
        // 若先 running() → true，再订阅 notified()，而任务恰好在两者之间执行了
        // is_running.store(false) + notify_waiters()，则通知对尚未订阅的 Notified 无效，
        // stop() 会等满 30 秒超时才返回。
        let notified = self.stopped_notify.notified();
        if self.running() {
            tokio::time::timeout(std::time::Duration::from_secs(30), notified)
                .await
                .ok();
        }
        self.session_info_map.clear();
    }

    pub fn description(&self) -> &String {
        &self.description
    }

    async fn async_receive_input(
        mut input: UnboundedReceiver<ProxyMessage>,
        session_info_map: SessionInfoMap,
    ) {
        while let Some(message) = input.recv().await {
            if let Err(err) = Self::input_internal(message, &session_info_map) {
                error!("inlet async_receive_input error: {}", err);
            }
        }
    }

    fn input_internal(
        message: ProxyMessage,
        session_info_map: &SessionInfoMap,
    ) -> anyhow::Result<()> {
        match &message {
            ProxyMessage::O2iConnect(session_id, success, error_msg) => {
                trace!(
                    "O2iConnect: session_id:{session_id}, success:{success}, error_msg:{error_msg}"
                );
                if let Some(session) = session_info_map.get(session_id) {
                    session.proxy_message_tx.send(message)?;
                }
            }
            ProxyMessage::O2iDisconnect(session_id) => {
                trace!("O2iDisconnect: session_id:{session_id}");
                if let Some(session) = session_info_map.get(session_id) {
                    // 读端可能持有 proxy_ctx 锁等待流控许可，而出口已不会再归还许可。
                    // 关闭流控让它放弃等待并释放锁，断开消息才能排在已收到的数据之后处理；
                    // 直接关闭 writer 会丢掉队列里尚未写给用户的数据。
                    session.common_info.flow_controller.close();
                    session.proxy_message_tx.send(message)?;
                }
            }
            ProxyMessage::O2iSendDataResult(session_id, data_len) => {
                if let Some(session) = session_info_map.get(session_id) {
                    session
                        .common_info
                        .flow_controller
                        .release_read_permit(*data_len);
                }
            }
            ProxyMessage::O2iRecvDataFrom(session_id, _data, _remote_addr) => {
                if let Some(session) = session_info_map.get(session_id) {
                    session.proxy_message_tx.send(message)?;
                }
            }
            ProxyMessage::O2iRecvData(session_id, _data) => {
                if let Some(session) = session_info_map.get(session_id) {
                    session.proxy_message_tx.send(message)?;
                }
            }
            _ => {
                return Err(anyhow!("Unknown message"));
            }
        }

        Ok(())
    }
}

struct InletSession {
    session_info_map: SessionInfoMap,
    /// Mutex 替代 RwLock: 两个访问点（poll_read task 和 proxy message task）
    /// 都持有**写锁**，RwLock 的"读共享"优势在此完全无法体现，反而因读写锁
    /// 内部状态更复杂而增加开销。Mutex 在 write-only 场景下更高效。
    proxy_ctx: Arc<Mutex<dyn ProxyContext + Send + Sync>>,
    proxy_ctx_data: Arc<ProxyContextData>,
    proxy_message_recv_task_cancel_token: Option<CancellationToken>,
    write_to_peer_tx: Option<UnboundedSender<WriterMessage>>,
}

impl InletSession {
    pub fn new(
        inlet_proxy_type: InletProxyType,
        output_addr: String,
        session_info_map: SessionInfoMap,
        is_compressed: bool,
        encryption_method: String,
        output: Sender<ProxyMessage>,
        data_ex: Arc<InletDataEx>,
        rate_limiter: Arc<RateLimiter>,
    ) -> Self {
        let proxy_ctx: Arc<Mutex<dyn ProxyContext + Send + Sync>> = match inlet_proxy_type {
            InletProxyType::SOCKS5 => Arc::new(Mutex::new(Socks5Context::new())),
            InletProxyType::HTTP => Arc::new(Mutex::new(HttpContext::new())),
            _ => Arc::new(Mutex::new(UniversalProxy::new())),
        };

        Self {
            session_info_map,
            proxy_ctx,
            proxy_ctx_data: Arc::new(ProxyContextData::new(
                inlet_proxy_type,
                output_addr,
                output,
                SessionCommonInfo::from_method_name(true, is_compressed, encryption_method)
                    .with_rate_limiter(rate_limiter),
                data_ex,
            )),
            proxy_message_recv_task_cancel_token: None,
            write_to_peer_tx: None,
        }
    }
}

#[async_trait]
impl SessionDelegate for InletSession {
    async fn on_session_start(
        &mut self,
        session_id: u32,
        addr: &SocketAddr,
        write_msg_tx: UnboundedSender<WriterMessage>,
    ) -> anyhow::Result<()> {
        trace!("inlet on session({session_id}) start {addr}");

        self.proxy_ctx_data.set_session_id(session_id);
        self.write_to_peer_tx = Some(write_msg_tx.clone());

        let (proxy_msg_tx, mut proxy_msg_rx) = mpsc::unbounded_channel::<ProxyMessage>();

        let token = CancellationToken::new();
        let cloned_token = token.clone();
        let context_cloned = self.proxy_ctx.clone();

        tokio::spawn(async move {
            loop {
                select! {
                    _ = cloned_token.cancelled() => { break; }
                    message = proxy_msg_rx.recv() => {
                        match message {
                            Some(message) => {
                                if let Err(err) = context_cloned
                                    .lock()
                                    .await
                                    .on_recv_proxy_message(message)
                                    .await
                                {
                                    error!("on_recv_proxy_message: {err}")
                                }
                            }
                            None => break,
                        }
                    }
                }
            }
        });

        self.proxy_message_recv_task_cancel_token = Some(token);

        // DashMap::insert 只锁对应 shard，不阻塞其他会话
        self.session_info_map.insert(
            session_id,
            SessionInfo {
                proxy_message_tx: proxy_msg_tx,
                common_info: self.proxy_ctx_data.common_data.clone(),
            },
        );

        let start_result = self
            .proxy_ctx
            .lock()
            .await
            .on_start(self.proxy_ctx_data.clone(), *addr, write_msg_tx)
            .await;
        if let Err(err) = start_result {
            if let Some(token) = self.proxy_message_recv_task_cancel_token.take() {
                token.cancel();
            }
            self.session_info_map.remove(&session_id);
            self.write_to_peer_tx = None;
            return Err(err);
        }

        Ok(())
    }

    async fn on_session_close(&mut self) -> anyhow::Result<()> {
        let session_id = self.proxy_ctx_data.get_session_id();
        trace!("inlet on session({}) close", session_id);

        if let Some(token) = self.proxy_message_recv_task_cancel_token.take() {
            token.cancel();
        }

        self.session_info_map.remove(&session_id);
        self.proxy_ctx
            .lock()
            .await
            .on_stop(self.proxy_ctx_data.clone())
            .await?;
        Ok(())
    }

    async fn on_recv_frame(&mut self, frame: Bytes) -> anyhow::Result<()> {
        // 在拿会话锁之前限速，等待期间出口发回的数据和断开消息照常处理。
        if self
            .proxy_ctx_data
            .common_data
            .throttle(frame.len())
            .await
            .is_err()
        {
            return Ok(());
        }
        let result = self
            .proxy_ctx
            .lock()
            .await
            .on_recv_peer_data(self.proxy_ctx_data.clone(), frame)
            .await;
        match result {
            // 出口已断开：丢弃数据但不结束读循环，让断开消息把已收到的数据写完再关闭连接。
            Err(err) if err.is::<PeerClosed>() => Ok(()),
            result => result,
        }
    }

    async fn is_ready_for_read(&self) -> bool {
        self.proxy_ctx.lock().await.is_ready_for_read()
    }

    fn read_deadline(&self) -> Option<Instant> {
        self.proxy_ctx_data.read_deadline()
    }

    fn max_additional_read(&self, buffer_len: usize) -> Option<usize> {
        self.proxy_ctx_data
            .read_deadline()
            .map(|_| 64 * 1024usize - buffer_len.min(64 * 1024))
    }

    async fn on_read_timeout(&mut self, buffer: &mut bytes::BytesMut) -> anyhow::Result<()> {
        // Proxy-message callbacks complete the handshake while holding this same lock. Keep
        // it through the deadline check and close enqueue so a timeout cannot race a success
        // response and close an established stream afterward.
        let _proxy_ctx = self.proxy_ctx.lock().await;
        if self.proxy_ctx_data.read_deadline().is_none() {
            return Ok(());
        }
        buffer.clear();
        if let Some(writer) = &self.write_to_peer_tx {
            writer.send(WriterMessage::Close)?;
        }
        Ok(())
    }

    async fn on_read_limit(&mut self, buffer: &mut bytes::BytesMut) -> anyhow::Result<()> {
        self.on_read_timeout(buffer).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::time::Duration;

    fn output_callback() -> OutputFuncType {
        Arc::new(|_| Box::pin(async {}) as Pin<Box<dyn Future<Output = ()> + Send>>)
    }

    fn test_data() -> InletDataEx {
        InletDataEx::new(String::new(), String::new())
    }

    #[tokio::test]
    async fn failed_bind_leaves_inlet_stopped_and_restartable() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = occupied.local_addr().unwrap().to_string();
        let mut inlet = Inlet::new(output_callback(), "test".into());
        assert!(inlet
            .start(
                InletProxyType::TCP,
                address.clone(),
                String::new(),
                false,
                "None".into(),
                test_data(),
            )
            .await
            .is_err());
        assert!(!inlet.running());
        assert!(inlet.input.is_none());

        drop(occupied);
        inlet
            .start(
                InletProxyType::TCP,
                address,
                String::new(),
                false,
                "None".into(),
                test_data(),
            )
            .await
            .unwrap();
        assert!(inlet.running());
        inlet.stop().await;
        assert!(!inlet.running());
    }

    #[tokio::test]
    async fn proxy_handshake_deadline_is_absolute_and_disarmed_on_completion() {
        let (output_tx, _output_rx) = mpsc::channel(1);
        let mut session = InletSession::new(
            InletProxyType::HTTP,
            String::new(),
            Arc::new(DashMap::new()),
            false,
            "None".into(),
            output_tx,
            Arc::new(test_data()),
            RateLimiter::unlimited(),
        );

        let deadline = session.read_deadline().unwrap();
        assert_eq!(session.read_deadline(), Some(deadline));
        session.proxy_ctx_data.complete_handshake();
        assert_eq!(session.read_deadline(), None);

        let (writer, mut writer_rx) = mpsc::unbounded_channel();
        session.write_to_peer_tx = Some(writer);
        let mut buffered = bytes::BytesMut::from(&b"established-data"[..]);
        session.on_read_timeout(&mut buffered).await.unwrap();
        assert_eq!(&buffered[..], b"established-data");
        assert!(writer_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn read_timeout_waits_for_handshake_completion_before_closing() {
        let (output_tx, _output_rx) = mpsc::channel(1);
        let mut session = InletSession::new(
            InletProxyType::HTTP,
            String::new(),
            Arc::new(DashMap::new()),
            false,
            "None".into(),
            output_tx,
            Arc::new(test_data()),
            RateLimiter::unlimited(),
        );
        let (writer, mut writer_rx) = mpsc::unbounded_channel();
        session.write_to_peer_tx = Some(writer);
        let mut buffered = bytes::BytesMut::from(&b"established-data"[..]);

        // Hold the proxy-context lock as an in-flight O2iConnect callback would. The timeout
        // must wait, then observe the completed handshake rather than enqueueing Close.
        let proxy_ctx = session.proxy_ctx.clone();
        let context_data = session.proxy_ctx_data.clone();
        let proxy_ctx_guard = proxy_ctx.lock().await;
        let timeout_task = tokio::spawn(async move {
            session.on_read_timeout(&mut buffered).await.unwrap();
            buffered
        });
        tokio::task::yield_now().await;
        assert!(writer_rx.try_recv().is_err());

        context_data.complete_handshake();
        drop(proxy_ctx_guard);

        let buffered = timeout_task.await.unwrap();
        assert_eq!(&buffered[..], b"established-data");
        assert!(writer_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn outlet_disconnect_reaches_a_reader_blocked_on_flow_control() {
        let (output_tx, mut output_rx) = mpsc::channel(16);
        let session_info_map: SessionInfoMap = Arc::new(DashMap::new());
        let mut session = InletSession::new(
            InletProxyType::TCP,
            String::new(),
            session_info_map.clone(),
            false,
            "None".into(),
            output_tx,
            Arc::new(test_data()),
            RateLimiter::unlimited(),
        );
        let (writer, mut writer_rx) = mpsc::unbounded_channel();
        let addr = "127.0.0.1:1".parse().unwrap();
        session.on_session_start(7, &addr, writer).await.unwrap();
        assert!(matches!(
            output_rx.recv().await,
            Some(ProxyMessage::I2oConnect(7, ..))
        ));
        Inlet::input_internal(
            ProxyMessage::O2iConnect(7, true, String::new()),
            &session_info_map,
        )
        .unwrap();
        while !session.is_ready_for_read().await {
            tokio::task::yield_now().await;
        }

        // 填满 4MB 窗口，出口不再归还许可，下一帧会持锁等待。
        session
            .on_recv_frame(Bytes::from(vec![0; 4 * 1024 * 1024]))
            .await
            .unwrap();
        let blocked = tokio::spawn(async move {
            let result = session.on_recv_frame(Bytes::from_static(b"stuck")).await;
            (session, result)
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!blocked.is_finished());

        // 出口发回最后一段数据后断开：数据必须先写给用户，再关闭连接。
        Inlet::input_internal(
            ProxyMessage::O2iRecvData(7, Bytes::from_static(b"tail")),
            &session_info_map,
        )
        .unwrap();
        Inlet::input_internal(ProxyMessage::O2iDisconnect(7), &session_info_map).unwrap();

        let (mut session, result) = tokio::time::timeout(Duration::from_secs(1), blocked)
            .await
            .expect("reader stayed blocked after the outlet disconnected")
            .unwrap();
        result.unwrap();
        let timeout = Duration::from_secs(1);
        match tokio::time::timeout(timeout, writer_rx.recv())
            .await
            .unwrap()
        {
            Some(WriterMessage::SendAndThen(data, _)) => assert_eq!(&data[..], b"tail"),
            _ => panic!("expected the tail data before close"),
        }
        assert!(matches!(
            tokio::time::timeout(timeout, writer_rx.recv())
                .await
                .unwrap(),
            Some(WriterMessage::Close)
        ));

        // 之后的用户数据直接丢弃，不再发往出口。
        session
            .on_recv_frame(Bytes::from_static(b"late"))
            .await
            .unwrap();
        assert!(matches!(
            output_rx.try_recv(),
            Ok(ProxyMessage::I2oSendData(7, _))
        ));
        assert!(output_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn rate_limited_reader_does_not_block_outlet_data_and_disconnect_cancels_it() {
        let (output_tx, mut output_rx) = mpsc::channel(16);
        let session_info_map: SessionInfoMap = Arc::new(DashMap::new());
        // 1 KiB/s：第二帧需要等待约 10 秒。
        let mut session = InletSession::new(
            InletProxyType::TCP,
            String::new(),
            session_info_map.clone(),
            false,
            "None".into(),
            output_tx,
            Arc::new(test_data()),
            RateLimiter::new(1024),
        );
        let (writer, mut writer_rx) = mpsc::unbounded_channel();
        let addr = "127.0.0.1:1".parse().unwrap();
        session.on_session_start(9, &addr, writer).await.unwrap();
        assert!(matches!(
            output_rx.recv().await,
            Some(ProxyMessage::I2oConnect(9, ..))
        ));
        Inlet::input_internal(
            ProxyMessage::O2iConnect(9, true, String::new()),
            &session_info_map,
        )
        .unwrap();
        while !session.is_ready_for_read().await {
            tokio::task::yield_now().await;
        }

        session
            .on_recv_frame(Bytes::from(vec![0; 100]))
            .await
            .unwrap();
        assert!(matches!(
            output_rx.recv().await,
            Some(ProxyMessage::I2oSendData(9, _))
        ));
        let blocked = tokio::spawn(async move {
            let result = session.on_recv_frame(Bytes::from(vec![0; 10 * 1024])).await;
            (session, result)
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!blocked.is_finished());

        // 上行在限速等待，下行数据仍然及时写给用户。
        Inlet::input_internal(
            ProxyMessage::O2iRecvData(9, Bytes::from_static(b"down")),
            &session_info_map,
        )
        .unwrap();
        match tokio::time::timeout(Duration::from_secs(1), writer_rx.recv())
            .await
            .unwrap()
        {
            Some(WriterMessage::SendAndThen(data, _)) => assert_eq!(&data[..], b"down"),
            _ => panic!("expected downstream data while upstream is throttled"),
        }

        Inlet::input_internal(ProxyMessage::O2iDisconnect(9), &session_info_map).unwrap();
        let (_session, result) = tokio::time::timeout(Duration::from_secs(1), blocked)
            .await
            .expect("disconnect must cancel the rate limit wait")
            .unwrap();
        result.unwrap();
        assert!(output_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn handshake_timeout_closes_incomplete_proxy_session() {
        let (output_tx, _output_rx) = mpsc::channel(1);
        let mut session = InletSession::new(
            InletProxyType::SOCKS5,
            String::new(),
            Arc::new(DashMap::new()),
            false,
            "None".into(),
            output_tx,
            Arc::new(test_data()),
            RateLimiter::unlimited(),
        );
        let (writer, mut writer_rx) = mpsc::unbounded_channel();
        session.write_to_peer_tx = Some(writer);
        let mut buffered = bytes::BytesMut::from(&b"partial"[..]);

        session.on_read_timeout(&mut buffered).await.unwrap();
        assert!(buffered.is_empty());
        assert!(matches!(writer_rx.recv().await, Some(WriterMessage::Close)));
    }
}
