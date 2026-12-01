mod handle_push;
mod handle_request;
mod handle_response;
use crate::global::config::{
    default_authentication_timeout_secs, default_frame_timeout_secs, GLOBAL_CONFIG,
};
use crate::global::forward_rule::{
    resolve_unsatisfied_sniff, select_forward_rule, SelectResult, ILLEGAL_TRAFFIC_SNIFF_MAX_BYTES,
    ILLEGAL_TRAFFIC_SNIFF_TIMEOUT,
};
use crate::global::manager::proxy::ProxyManager;
use crate::global::GLOBAL_DB_POOL;
use crate::orm_entity::login_history;
use crate::player::Player;
use anyhow::anyhow;
use async_trait::async_trait;
use byteorder::{BigEndian, ByteOrder};
use bytes::{Bytes, BytesMut};
use chrono::Utc;
use log::{debug, error, trace};
use np_base::net::session_delegate::SessionDelegate;
use np_base::net::WriterMessage;
use np_proto::message_map::{encode_raw_message, get_message_id, get_message_size, MessageType};
use np_proto::{generic, message_map};
use sea_orm::ActiveValue::Set;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait};
use socket2::{SockRef, TcpKeepalive};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicU64};
use std::sync::Arc;
use std::time::{Duration, Instant as StdInstant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::RwLock;
use tokio::time::Instant;

/// `Peer` 当前承载的连接角色。
///
/// `Control` 是完整登录后的控制连接，负责账号在线状态和控制消息。
/// `Forward` 是通过临时令牌绑定的转发连接或 QUIC 流，只承载代理流量，不记录登录历史，也不顶掉控制连接。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PeerConnectionKind {
    /// 尚未完成登录或临时令牌绑定。
    Unknown,
    /// 完整登录后的控制连接。
    Control,
    /// 临时令牌绑定后的转发连接。
    Forward,
}

/// 服务端接收到的一条套接字连接或 QUIC 流的运行状态。
///
/// `Peer` 初始为 `Unknown`，完整登录后变为 `Control`，通过临时令牌绑定后变为 `Forward`。
/// 显式区分角色可以避免转发连接被误当作新的用户登录。
pub struct Peer {
    /// 当前连接所在监听器的协议名。
    connection_protocol: &'static str,
    /// 当前连接的写消息通道。
    tx: Option<UnboundedSender<WriterMessage>>,
    /// 当前连接绑定的在线用户；未登录或未完成令牌绑定时为空。
    player: Option<Arc<RwLock<Player>>>,
    /// `net_session` 分配的会话 ID。
    session_id: u32,
    /// 转发连接 ID；控制连接默认使用 `session_id` 派生。
    connection_id: u64,
    /// 当前连接角色，用于区分控制连接和转发连接。
    connection_kind: PeerConnectionKind,
    /// 非 npipe 协议流量命中转发规则后使用的原始 TCP 转发写半边。
    traffic_forward_writer: Option<WriteHalf<TcpStream>>,
    /// 当前连接的远端地址。
    addr: SocketAddr,
    /// 入站流量计数器，从 `Player` 克隆的共享引用，用于无锁累加。
    traffic_rx: Option<Arc<AtomicU64>>,
    /// 出站流量计数器，从 `Player` 克隆的共享引用，用于无锁累加。
    traffic_tx: Option<Arc<AtomicU64>>,
    /// 最后收到客户端消息的时间，从 `Player` 克隆的共享引用，无锁更新。
    last_recv_time: Option<Arc<AtomicI64>>,
    /// 登录历史记录 ID，用于登出时更新记录。
    login_record_id: u32,
    /// 非法流量嗅探截止时间。自首个非 0x21 字节时设置，不会随后续字节刷新。
    sniff_deadline: Option<StdInstant>,
    authentication_deadline: Option<StdInstant>,
    frame_deadline: Option<StdInstant>,
    frame_timeout: Duration,
}

impl Peer {
    pub(crate) fn new(connection_protocol: &'static str) -> Self {
        Peer {
            connection_protocol,
            tx: None,
            player: None,
            session_id: 0,
            connection_id: 0,
            connection_kind: PeerConnectionKind::Unknown,
            traffic_forward_writer: None,
            addr: SocketAddr::from(([0, 0, 0, 0], 0)),
            traffic_rx: None,
            traffic_tx: None,
            last_recv_time: None,
            login_record_id: 0,
            sniff_deadline: None,
            authentication_deadline: Some(
                StdInstant::now() + Duration::from_secs(default_authentication_timeout_secs()),
            ),
            frame_deadline: None,
            frame_timeout: Duration::from_secs(default_frame_timeout_secs()),
        }
    }

    #[inline]
    pub(crate) async fn send_response(
        &self,
        serial: i32,
        message: &MessageType,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(serial < 0, "invalid request serial");
        let response_serial = serial
            .checked_neg()
            .ok_or_else(|| anyhow!("invalid request serial"))?;
        // 委托给 Player::send_response，统一统计出站流量
        if self.connection_kind == PeerConnectionKind::Control {
            if let Some(ref player) = self.player {
                return player.read().await.send_response(serial, message);
            }
        }
        package_and_send_message(&self.tx, response_serial, message, true)
    }

    #[inline]
    pub(crate) fn mark_control_connection(&mut self) {
        self.connection_kind = PeerConnectionKind::Control;
        self.connection_id = u64::from(self.session_id);
        self.authentication_deadline = None;
    }

    #[inline]
    pub(crate) fn mark_forward_connection(&mut self, connection_id: u64) {
        self.connection_kind = PeerConnectionKind::Forward;
        self.connection_id = connection_id;
        self.authentication_deadline = None;
    }

    #[inline]
    pub(crate) fn tx(&self) -> Option<UnboundedSender<WriterMessage>> {
        self.tx.clone()
    }

    #[inline]
    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    #[inline]
    pub(crate) fn session_id(&self) -> u32 {
        self.session_id
    }

    #[inline]
    pub(crate) fn connection_protocol(&self) -> &'static str {
        self.connection_protocol
    }

    // #[inline]
    // pub(crate) async fn send_request(&self, _message: &MessageType) -> anyhow::Result<MessageType> {
    //     todo!();
    // }

    #[inline]
    #[allow(dead_code)]
    pub(crate) async fn send_push(&self, message: &MessageType) -> anyhow::Result<()> {
        // 委托给 Player::send_push，统一统计出站流量
        if self.connection_kind == PeerConnectionKind::Control {
            if let Some(ref player) = self.player {
                return player.read().await.send_push(message);
            }
        }
        package_and_send_message(&self.tx, 0, message, true)
    }

    pub async fn handle_message(
        &mut self,
        serial: i32,
        message: MessageType,
    ) -> anyhow::Result<MessageType> {
        match serial {
            s if s < 0 => self.handle_request(message).await,
            s if s > 0 => {
                self.handle_response(message).await?;
                Ok(MessageType::None)
            }
            _ => {
                // serial == 0
                self.handle_push(message).await?;
                Ok(MessageType::None)
            }
        }
    }

    // 模拟http 404请求结果
    async fn send_http_404_response(&self) -> anyhow::Result<()> {
        if let Some(ref tx) = self.tx {
            let now: chrono::DateTime<chrono::Utc> = chrono::Utc::now();
            let formatted_time = now.format("%a, %d %b %Y %H:%M:%S GMT").to_string();

            let str = format!(
                "HTTP/1.1 400 Bad Request\r\n\
                Server: nginx\r\n\
                Date: {formatted_time}\r\n\
                Content-Type: text/html\r\n\
                Content-Length: 150\r\n\
                Connection: close\r\n\
                \r\n\
                <html>\r\n\
                <head><title>400 Bad Request</title></head>\r\n\
                <body>\r\n\
                <center><h1>400 Bad Request</h1></center>\r\n\
                <hr><center>nginx</center>\r\n\
                </body>\r\n\
                </html>\r\n\
                "
            );

            tx.send(WriterMessage::Send(str.into(), true))?;
            tx.send(WriterMessage::Close)?;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        Ok(())
    }

    fn arm_sniff_deadline(&mut self) {
        if self.sniff_deadline.is_none() && self.traffic_forward_writer.is_none() {
            self.sniff_deadline = Some(StdInstant::now() + ILLEGAL_TRAFFIC_SNIFF_TIMEOUT);
        }
    }

    fn clear_sniff_deadline(&mut self) {
        self.sniff_deadline = None;
    }

    fn is_sniffing(&self) -> bool {
        self.sniff_deadline.is_some() && self.traffic_forward_writer.is_none()
    }

    /// 创建流量转发通道
    async fn create_traffic_forward_channel(&mut self, addr: SocketAddr) -> anyhow::Result<()> {
        if let Some(ref tx) = self.tx {
            let timeout = self
                .authentication_deadline
                .map(|d| d.saturating_duration_since(StdInstant::now()))
                .unwrap_or(Duration::from_secs(default_authentication_timeout_secs()));
            let stream = tokio::time::timeout(timeout, TcpStream::connect(addr)).await??;

            // 设置 TCP 保活。
            let ka = TcpKeepalive::new().with_time(Duration::from_secs(30));
            let sf = SockRef::from(&stream);
            sf.set_tcp_keepalive(&ka)?;

            let (mut reader, writer) = tokio::io::split(stream);

            let tx = tx.clone();
            tokio::spawn(async move {
                let mut buffer = BytesMut::with_capacity(4096);

                while let Ok(size) = reader.read_buf(&mut buffer).await {
                    if size == 0 {
                        break;
                    }
                    let frame = buffer.split().freeze();
                    let _ = tx.send(WriterMessage::Send(frame, true));
                }

                let _ = tx.send(WriterMessage::Close);
            });
            self.traffic_forward_writer = Some(writer);
            self.clear_sniff_deadline();
            self.authentication_deadline = None;
            self.frame_deadline = None;
            Ok(())
        } else {
            Err(anyhow!("tx is none"))
        }
    }

    /// 将当前缓冲作为已读流量交给目标。调用后 buffer 被消费。
    async fn forward_buffered_illegal_traffic(
        &mut self,
        target: SocketAddr,
        buffer: &mut BytesMut,
    ) -> anyhow::Result<()> {
        self.create_traffic_forward_channel(target).await?;
        if let Some(ref mut writer) = self.traffic_forward_writer {
            if !buffer.is_empty() {
                let frame = buffer.split().freeze();
                writer.write_all(&frame).await?;
            }
        }
        Ok(())
    }

    /// 超时、上限或嗅探中 EOF：半截前缀不算命中；有 any 则原样转交已读字节。
    /// 无 any 时直接关闭，不再走 5 秒 404 页面，以免慢连接占用会话。
    async fn finalize_unsatisfied_sniff(&mut self, buffer: &mut BytesMut) -> anyhow::Result<()> {
        let rules = &GLOBAL_CONFIG.forward_rules;
        match resolve_unsatisfied_sniff(rules, buffer) {
            SelectResult::Selected(idx) => {
                let target = rules[idx].target;
                self.forward_buffered_illegal_traffic(target, buffer).await
            }
            SelectResult::NeedMore | SelectResult::None => {
                self.clear_sniff_deadline();
                Err(anyhow!("No forward rule matched"))
            }
        }
    }

    /// 对非 npipe 首包做增量选择。NeedMore 时不消费缓冲。
    async fn try_select_illegal_traffic(&mut self, buffer: &mut BytesMut) -> anyhow::Result<()> {
        self.arm_sniff_deadline();
        if buffer.len() >= ILLEGAL_TRAFFIC_SNIFF_MAX_BYTES {
            self.finalize_unsatisfied_sniff(buffer).await?;
            return Ok(());
        }
        match select_forward_rule(&GLOBAL_CONFIG.forward_rules, buffer) {
            SelectResult::Selected(idx) => {
                let target = GLOBAL_CONFIG.forward_rules[idx].target;
                self.forward_buffered_illegal_traffic(target, buffer).await
            }
            SelectResult::NeedMore => Ok(()),
            SelectResult::None => {
                self.clear_sniff_deadline();
                debug!("bad flag");
                self.send_http_404_response().await?;
                Err(anyhow!("Bad flag"))
            }
        }
    }

    async fn close_session(&mut self, db: Option<&DatabaseConnection>) -> anyhow::Result<()> {
        self.tx.take();
        let login_record_id = std::mem::take(&mut self.login_record_id);

        // Session cleanup must complete before any fallible database operation.
        if let Some(player) = self.player.take() {
            let failed_sessions = {
                let mut p = player.write().await;
                match self.connection_kind {
                    PeerConnectionKind::Control | PeerConnectionKind::Unknown => {
                        if p.get_session_id() == self.session_id {
                            p.on_disconnect_session();
                        }
                        Vec::new()
                    }
                    PeerConnectionKind::Forward => {
                        p.remove_forward_connection(self.connection_id, self.session_id)
                    }
                }
            };
            // 玩家锁已释放：通知会再次获取两端玩家的锁。
            ProxyManager::fail_forward_sessions(failed_sessions).await;
        }
        if let Some(mut writer) = self.traffic_forward_writer.take() {
            let _ = writer.shutdown().await;
        }

        if login_record_id > 0 {
            if let Some(db) = db {
                let result: anyhow::Result<()> = async {
                    if let Some(record) = login_history::Entity::find_by_id(login_record_id)
                        .one(db)
                        .await?
                    {
                        let now = Utc::now().naive_utc();
                        let duration = (now - record.login_time).num_seconds().max(0) as i32;
                        let mut active: login_history::ActiveModel = record.into();
                        active.logout_time = Set(Some(now));
                        active.duration_secs = Set(Some(duration));
                        active.update(db).await?;
                    }
                    Ok(())
                }
                .await;
                if let Err(error) = result {
                    error!("update login history logout failed, record_id:{login_record_id}, error:{error}");
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl SessionDelegate for Peer {
    async fn on_session_start(
        &mut self,
        session_id: u32,
        addr: &SocketAddr,
        tx: UnboundedSender<WriterMessage>,
    ) -> anyhow::Result<()> {
        self.tx = Some(tx);
        self.session_id = session_id;
        self.addr = *addr;
        self.authentication_deadline = Some(
            StdInstant::now()
                + Duration::from_secs(GLOBAL_CONFIG.authentication_timeout_secs.max(1)),
        );
        self.frame_timeout = Duration::from_secs(GLOBAL_CONFIG.frame_timeout_secs.max(1));
        Ok(())
    }

    // 会话关闭回调
    async fn on_session_close(&mut self) -> anyhow::Result<()> {
        self.close_session(GLOBAL_DB_POOL.get()).await
    }

    fn read_deadline(&self) -> Option<StdInstant> {
        [
            self.authentication_deadline,
            self.frame_deadline,
            self.sniff_deadline,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn max_additional_read(&self, buffer_len: usize) -> Option<usize> {
        // Bound the first read before its leading byte can arm sniffing.
        // Pending npipe frames and established forwarding remain unrestricted.
        if self.traffic_forward_writer.is_none() && (buffer_len == 0 || self.is_sniffing()) {
            Some(ILLEGAL_TRAFFIC_SNIFF_MAX_BYTES.saturating_sub(buffer_len))
        } else {
            None
        }
    }

    async fn on_read_timeout(&mut self, buffer: &mut BytesMut) -> anyhow::Result<()> {
        let now = StdInstant::now();
        anyhow::ensure!(
            !self.authentication_deadline.is_some_and(|d| d <= now),
            "authentication deadline reached"
        );
        anyhow::ensure!(
            !self.frame_deadline.is_some_and(|d| d <= now),
            "frame deadline reached"
        );
        if self.is_sniffing() {
            self.finalize_unsatisfied_sniff(buffer).await?;
        }
        Ok(())
    }

    async fn on_read_limit(&mut self, buffer: &mut BytesMut) -> anyhow::Result<()> {
        if self.is_sniffing() {
            self.finalize_unsatisfied_sniff(buffer).await?;
        }
        Ok(())
    }

    async fn on_read_eof(&mut self, buffer: &mut BytesMut) -> anyhow::Result<()> {
        // 仅在非法流量嗅探未决时把已读字节交给 any；npipe 半包仍按原语义随会话关闭丢弃。
        if self.is_sniffing() && !buffer.is_empty() && buffer[0] != 33u8 {
            self.finalize_unsatisfied_sniff(buffer).await?;
        }
        Ok(())
    }

    /// 数据粘包处理
    ///
    /// 注意：这个函数只能使用消耗 buffer 数据的函数，否则框架会一直循环调用本函数来驱动处理消息
    ///
    async fn on_try_extract_frame(
        &mut self,
        buffer: &mut BytesMut,
    ) -> anyhow::Result<Option<Bytes>> {
        if !buffer.is_empty() && buffer[0] != 33u8 && self.traffic_forward_writer.is_none() {
            self.try_select_illegal_traffic(buffer).await?;
        }

        if let Some(ref mut writer) = self.traffic_forward_writer {
            if !buffer.is_empty() {
                let frame = buffer.split().freeze();
                writer.write_all(&frame).await?;
            }
            return Ok(None);
        }

        // 非法流量仍在等待更多字节：不要进入 npipe 拆包。
        if !buffer.is_empty() && buffer[0] != 33u8 {
            return Ok(None);
        }

        if !buffer.is_empty() && self.frame_deadline.is_none() {
            self.frame_deadline = Some(StdInstant::now() + self.frame_timeout);
        }

        // 数据小于5字节,继续读取数据
        if buffer.len() < 5 {
            return Ok(None);
        }

        // 读取包长度
        let buf = buffer.get(1..5).unwrap();
        let len = BigEndian::read_u32(buf) as usize;

        // 超出最大限制
        if len == 0 || len >= 1024 * 1024 * 2 {
            debug!("Message too long");
            self.send_http_404_response().await?;
            return Err(anyhow!("Message too long"));
        }

        // 数据不够,继续读取数据
        if buffer.len() < 5 + len {
            return Ok(None);
        }

        // 拆出这个包的数据
        let frame = buffer.split_to(5 + len).split_off(5).freeze();
        self.frame_deadline = None;

        Ok(Some(frame))
    }

    // 收到一个完整的消息包
    async fn on_recv_frame(&mut self, frame: Bytes) -> anyhow::Result<()> {
        if frame.len() < 8 {
            debug!("message length is too small");
            self.send_http_404_response().await?;
            return Err(anyhow!("message length is too small"));
        }

        // 消息序号
        let serial: i32 = BigEndian::read_i32(&frame[0..4]);
        anyhow::ensure!(serial != i32::MIN, "invalid request serial");
        // 消息类型id
        let msg_id: u32 = BigEndian::read_u32(&frame[4..8]);

        // 无锁更新玩家最后收到消息时间
        if let Some(ref last_recv_time) = self.last_recv_time {
            last_recv_time.store(Utc::now().timestamp(), std::sync::atomic::Ordering::Relaxed);
        }

        match message_map::decode_message(msg_id, &frame[8..]) {
            Ok(message) => {
                let start_time = Instant::now();

                let result = self.handle_message(serial, message).await;

                // 记录耗时比较长的接口
                let ms = Instant::now().duration_since(start_time).as_millis();
                if ms > 20 {
                    trace!("Request {} consumes {}ms", msg_id, ms);
                }

                match result {
                    Ok(msg) => {
                        if serial < 0 {
                            if let MessageType::None = msg {
                                // 请求不应该不回复
                                error!("The response to request {} is empty", msg_id);
                                self.send_response(
                                    serial,
                                    &MessageType::GenericError(generic::Error {
                                        number: generic::ErrorCode::InternalError.into(),
                                        message: "response is empty".to_string(),
                                    }),
                                )
                                .await?;
                            } else {
                                self.send_response(serial, &msg).await?;
                            }
                        }
                    }
                    Err(err) => {
                        error!("Request error: {}, message id: {}", err, msg_id);

                        if serial >= 0 {
                            return Err(err);
                        }
                        self.send_response(
                            serial,
                            &MessageType::GenericError(generic::Error {
                                number: generic::ErrorCode::InternalError.into(),
                                message: format!("{}", err),
                            }),
                        )
                        .await?;
                    }
                }
            }
            Err(err) => {
                debug!("decode message error: {err}");
                // Only requests have response serials; malformed pushes/responses close quietly.
                if serial < 0 {
                    self.send_response(
                        serial,
                        &MessageType::GenericError(generic::Error {
                            number: generic::ErrorCode::InternalError.into(),
                            message: format!("decode message error: {}", err),
                        }),
                    )
                    .await?;
                }

                return Err(anyhow!(err));
            }
        }

        Ok(())
    }
}

#[inline]
pub(crate) fn package_and_send_message(
    tx: &Option<UnboundedSender<WriterMessage>>,
    serial: i32,
    message: &MessageType,
    flush: bool,
) -> anyhow::Result<()> {
    if let Some(ref tx) = tx {
        if let Some(message_id) = get_message_id(message) {
            let message_size = get_message_size(message);
            let mut buf = Vec::with_capacity(message_size + 14);

            byteorder::WriteBytesExt::write_u8(&mut buf, 33u8)?;
            byteorder::WriteBytesExt::write_u32::<BigEndian>(&mut buf, (8 + message_size) as u32)?;
            byteorder::WriteBytesExt::write_i32::<BigEndian>(&mut buf, serial)?;
            byteorder::WriteBytesExt::write_u32::<BigEndian>(&mut buf, message_id)?;
            encode_raw_message(message, &mut buf);

            if let Err(error) = tx.send(WriterMessage::Send(Bytes::from(buf), flush)) {
                error!("Failed to send message: {}", error);
                return Err(anyhow!("Failed to send message: {}", error));
            }
        }
    } else {
        debug!("tx is none, cannot send message");
    }
    Ok(())
}

#[cfg(test)]
mod npipe_frame_tests {
    use super::*;
    use bytes::BytesMut;

    #[test]
    fn initial_read_is_limited_before_sniffing_starts() {
        let mut peer = Peer::new("tcp");
        assert!(peer.read_deadline().is_some());
        assert_eq!(
            peer.max_additional_read(0),
            Some(ILLEGAL_TRAFFIC_SNIFF_MAX_BYTES)
        );

        peer.arm_sniff_deadline();
        assert_eq!(
            peer.max_additional_read(1),
            Some(ILLEGAL_TRAFFIC_SNIFF_MAX_BYTES - 1)
        );
        assert_eq!(
            peer.max_additional_read(ILLEGAL_TRAFFIC_SNIFF_MAX_BYTES),
            Some(0)
        );
    }

    #[tokio::test]
    async fn npipe_frame_larger_than_sniff_limit_can_finish() {
        let mut peer = Peer::new("tcp");
        let payload = vec![0x42; ILLEGAL_TRAFFIC_SNIFF_MAX_BYTES * 2];
        let mut raw = vec![33u8];
        raw.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        raw.extend_from_slice(&payload);
        let mut buf = BytesMut::from(&raw[..ILLEGAL_TRAFFIC_SNIFF_MAX_BYTES]);

        assert!(peer.on_try_extract_frame(&mut buf).await.unwrap().is_none());
        assert!(peer.frame_deadline.is_some());
        assert_eq!(peer.max_additional_read(buf.len()), None);

        buf.extend_from_slice(&raw[ILLEGAL_TRAFFIC_SNIFF_MAX_BYTES..]);
        let frame = peer.on_try_extract_frame(&mut buf).await.unwrap().unwrap();
        assert_eq!(&frame[..], &payload[..]);
        assert!(buf.is_empty());
    }

    #[tokio::test]
    async fn npipe_incomplete_header_is_not_consumed() {
        let mut peer = Peer::new("tcp");
        let mut buf = BytesMut::from(&b"\x21\x00\x00"[..]);
        let out = peer.on_try_extract_frame(&mut buf).await.unwrap();
        assert!(out.is_none());
        assert_eq!(&buf[..], b"\x21\x00\x00");
        assert!(peer.sniff_deadline.is_none());
        assert!(peer.traffic_forward_writer.is_none());
    }

    #[tokio::test]
    async fn npipe_complete_frame_is_extracted() {
        let mut peer = Peer::new("tcp");
        // flag + u32be length=8 + 8-byte payload
        let mut raw = vec![33u8, 0, 0, 0, 8];
        raw.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let mut buf = BytesMut::from(&raw[..]);
        let out = peer.on_try_extract_frame(&mut buf).await.unwrap().unwrap();
        assert_eq!(&out[..], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(buf.is_empty());
        assert!(peer.sniff_deadline.is_none());
    }

    #[tokio::test]
    async fn npipe_length_waits_for_body() {
        let mut peer = Peer::new("tcp");
        let mut raw = vec![33u8, 0, 0, 0, 8];
        raw.extend_from_slice(&[1, 2, 3]); // short body
        let mut buf = BytesMut::from(&raw[..]);
        let out = peer.on_try_extract_frame(&mut buf).await.unwrap();
        assert!(out.is_none());
        assert_eq!(buf.len(), raw.len());
        assert!(peer.sniff_deadline.is_none());
    }

    #[tokio::test]
    async fn unauthenticated_deadline_cannot_be_refreshed_by_partial_frames() {
        let mut peer = Peer::new("tcp");
        let deadline = StdInstant::now() - Duration::from_millis(1);
        peer.authentication_deadline = Some(deadline);
        let mut buffer = BytesMut::from(&b"\x21\x00\x00"[..]);
        peer.on_try_extract_frame(&mut buffer).await.unwrap();
        assert_eq!(peer.read_deadline(), Some(deadline));
        assert!(peer.on_read_timeout(&mut buffer).await.is_err());
    }

    #[tokio::test]
    async fn authenticated_partial_frame_has_a_fixed_deadline() {
        let mut peer = Peer::new("tcp");
        peer.mark_control_connection();
        assert_eq!(peer.read_deadline(), None);
        let mut buffer = BytesMut::from(&b"\x21\x00"[..]);
        peer.on_try_extract_frame(&mut buffer).await.unwrap();
        let deadline = peer.read_deadline().unwrap();
        buffer.extend_from_slice(&[0]);
        peer.on_try_extract_frame(&mut buffer).await.unwrap();
        assert_eq!(peer.read_deadline(), Some(deadline));
        peer.frame_deadline = Some(StdInstant::now() - Duration::from_millis(1));
        assert!(peer.on_read_timeout(&mut buffer).await.is_err());
    }

    #[tokio::test]
    async fn malformed_message_serials_close_without_panicking_or_invalid_replies() {
        for serial in [0_i32, 1, -1, i32::MIN] {
            let mut peer = Peer::new("tcp");
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            peer.tx = Some(tx);
            let mut frame = Vec::new();
            frame.extend_from_slice(&serial.to_be_bytes());
            frame.extend_from_slice(&u32::MAX.to_be_bytes());
            assert!(peer.on_recv_frame(Bytes::from(frame)).await.is_err());
            if serial == -1 {
                let WriterMessage::Send(frame, _) = rx.try_recv().unwrap() else {
                    panic!("expected error response");
                };
                assert_eq!(BigEndian::read_i32(&frame[5..9]), 1);
            } else {
                assert!(rx.try_recv().is_err());
            }
            assert!(
                peer.send_response(serial, &MessageType::None)
                    .await
                    .is_err()
                    || serial == -1
            );
        }
    }

    #[tokio::test]
    async fn database_failure_cannot_skip_control_or_forward_cleanup() {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        db.close_by_ref().await.unwrap();
        let player = Player::new(123);
        let addr = "127.0.0.1:1234".parse().unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let token = {
            let mut p = player.write().await;
            p.on_connect_session(10, tx, &addr, "tcp");
            let token = p.configure_transport(2, 0, 60, false);
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            p.add_forward_connection(20, 20, tx, &addr).unwrap();
            token
        };
        let mut forward = Peer::new("tcp");
        forward.player = Some(player.clone());
        forward.session_id = 20;
        forward.mark_forward_connection(20);
        forward.login_record_id = 1;
        forward.close_session(Some(&db)).await.unwrap();
        assert!(!player.read().await.has_forward_connections());
        assert!(player.read().await.is_valid_transport_token(&token));

        let mut control = Peer::new("tcp");
        control.player = Some(player.clone());
        control.session_id = 10;
        control.mark_control_connection();
        control.login_record_id = 2;
        control.close_session(Some(&db)).await.unwrap();
        assert!(!player.read().await.is_online());
        assert!(!player.read().await.is_valid_transport_token(&token));
        assert_eq!(control.login_record_id, 0);
        assert!(control.player.is_none());
    }
}
