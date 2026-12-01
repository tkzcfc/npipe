pub mod target_addr;

use crate::net::{udp_socket, SendMessageFuncType, WriterMessage};
use crate::proxy::common::SessionCommonInfo;
use crate::proxy::inlet::InletProxyType;
use crate::proxy::proxy_context::{ProxyContext, ProxyContextData};
use crate::proxy::socks5::target_addr::TargetAddr;
use crate::proxy::ProxyMessage;
use anyhow::anyhow;
use async_trait::async_trait;
use base64::prelude::BASE64_STANDARD;
use base64::Engine;
use bytes::Bytes;
use log::{error, warn};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::select;
use tokio::sync::mpsc::{Sender, UnboundedSender};
use tokio_util::sync::CancellationToken;

const SOCKS5_VERSION: u8 = 0x05;
const MAX_SOCKS5_HANDSHAKE: usize = 64 * 1024;

const SOCKS5_AUTH_METHOD_NONE: u8 = 0x00;
// const SOCKS5_AUTH_METHOD_GSSAPI: u8 = 0x01; // not support
const SOCKS5_AUTH_METHOD_PASSWORD: u8 = 0x02;
const SOCKS5_AUTH_METHOD_NOT_ACCEPTABLE: u8 = 0xff;

const SOCKS5_CMD_TCP_CONNECT: u8 = 0x01;
const SOCKS5_CMD_TCP_BIND: u8 = 0x02;
const SOCKS5_CMD_UDP_ASSOCIATE: u8 = 0x03;

const SOCKS5_ADDR_TYPE_IPV4: u8 = 0x01;
const SOCKS5_ADDR_TYPE_DOMAIN_NAME: u8 = 0x03;
const SOCKS5_ADDR_TYPE_IPV6: u8 = 0x04;

///
///tcp流程:
///       有密码模式
///               Init -> Verification -> Connect -> Connecting -> RunWithTcp
///       无密码模式
///               Init -> Connect -> Connecting -> RunWithTcp
///
///udp流程:
///       有密码模式
///               Init -> Verification -> Connect -> Connecting -> RunWithUdp
///       无密码模式
///               Init -> Connect -> Connecting -> RunWithUdp
///
#[derive(Debug)]
enum Status {
    Init,
    Verification,
    Connect,
    Connecting(bool),
    /// 运行中
    RunWithTcp,
    /// 运行中
    RunWithUdp(Arc<UdpSocket>),
}

pub struct Socks5Context {
    status: Status,
    buffer: Vec<u8>,
    pending_data: Vec<u8>,
    write_to_peer_tx: Option<UnboundedSender<WriterMessage>>,
    target_addr: Option<TargetAddr>,

    udp_task_cancel_token: Option<CancellationToken>,

    ctx_data: Option<Arc<ProxyContextData>>,

    peer_addr: Option<SocketAddr>,
}

#[async_trait]
impl ProxyContext for Socks5Context {
    async fn on_start(
        &mut self,
        ctx_data: Arc<ProxyContextData>,
        peer_addr: SocketAddr,
        write_to_peer_tx: UnboundedSender<WriterMessage>,
    ) -> anyhow::Result<()> {
        self.write_to_peer_tx = Some(write_to_peer_tx.clone());
        self.ctx_data = Some(ctx_data.clone());
        self.peer_addr = Some(peer_addr);

        Ok(())
    }

    async fn on_recv_peer_data(
        &mut self,
        ctx_data: Arc<ProxyContextData>,
        data: Bytes,
    ) -> anyhow::Result<()> {
        let stage = match &self.status {
            Status::Init => 0,
            Status::Verification => 1,
            Status::Connect => 2,
            Status::Connecting(true) => 3,
            Status::Connecting(false) => 4,
            Status::RunWithTcp => 5,
            Status::RunWithUdp(_) => 6,
        };
        match stage {
            0..=2 => {
                self.append_handshake(&data)?;
                loop {
                    let old_status = match &self.status {
                        Status::Init => 0,
                        Status::Verification => 1,
                        Status::Connect => 2,
                        _ => break,
                    };
                    match old_status {
                        0 => self.on_socks5_init()?,
                        1 => self.on_socks5_verification()?,
                        2 => self.on_socks5_connect().await?,
                        _ => unreachable!(),
                    }
                    let new_status = match &self.status {
                        Status::Init => 0,
                        Status::Verification => 1,
                        Status::Connect => 2,
                        _ => break,
                    };
                    if new_status == old_status {
                        break;
                    }
                }
            }
            3 => {
                if self.pending_data.len().saturating_add(data.len()) > MAX_SOCKS5_HANDSHAKE {
                    anyhow::bail!("socks5 pending data exceeds {MAX_SOCKS5_HANDSHAKE} bytes");
                }
                self.pending_data.extend_from_slice(&data);
            }
            4 => {}
            5 => {
                let encoded = ctx_data
                    .common_data
                    .encode_data_and_limiting(data) // data: Bytes，无需 to_vec()
                    .await?;
                ctx_data
                    .output
                    .send(ProxyMessage::I2oSendData(
                        ctx_data.get_session_id(),
                        encoded,
                    ))
                    .await?;
            }
            6 => {
                warn!("SOCKS5_CMD_UDP_ASSOCIATE mode should not receive other data");
            }
            _ => unreachable!("unknown SOCKS5 state"),
        }

        Ok(())
    }

    async fn on_recv_proxy_message(&mut self, proxy_message: ProxyMessage) -> anyhow::Result<()> {
        match proxy_message {
            ProxyMessage::O2iConnect(_session_id, success, error_msg) => {
                if !success {
                    error!("socks5 connect error: {error_msg}");
                }
                self.on_recv_o2i_connect(success).await?;
            }

            ProxyMessage::O2iRecvData(session_id, data) => {
                self.on_recv_o2i_recv_data(session_id, data).await?;
            }
            ProxyMessage::O2iRecvDataFrom(session_id, data, peer_addr) => {
                self.on_recv_o2i_recv_data_from(session_id, data, peer_addr)
                    .await?;
            }
            ProxyMessage::O2iDisconnect(_) => {
                self.write_to_peer_tx
                    .as_ref()
                    .unwrap()
                    .send(WriterMessage::Close)?;
            }
            _ => {}
        }
        Ok(())
    }
    async fn on_stop(&mut self, ctx_data: Arc<ProxyContextData>) -> anyhow::Result<()> {
        if let Some(token) = self.udp_task_cancel_token.take() {
            token.cancel();
        }
        ctx_data
            .output
            .send(ProxyMessage::I2oDisconnect(ctx_data.get_session_id()))
            .await?;
        Ok(())
    }

    fn is_ready_for_read(&self) -> bool {
        true
    }
}

impl Socks5Context {
    pub fn new() -> Self {
        Self {
            status: Status::Init,
            buffer: vec![],
            pending_data: vec![],
            write_to_peer_tx: None,
            target_addr: None,
            udp_task_cancel_token: None,
            ctx_data: None,
            peer_addr: None,
        }
    }

    fn append_handshake(&mut self, data: &[u8]) -> anyhow::Result<()> {
        if self.buffer.len().saturating_add(data.len()) > MAX_SOCKS5_HANDSHAKE {
            anyhow::bail!("socks5 handshake exceeds {MAX_SOCKS5_HANDSHAKE} bytes");
        }
        self.buffer.extend_from_slice(data);
        Ok(())
    }

    fn on_socks5_init(&mut self) -> anyhow::Result<()> {
        // +----+----------+----------+
        // |VER | NMETHODS | METHODS  |
        // +----+----------+----------+
        // | 1  |    1     | 1 to 255 |
        // +----+----------+----------+

        if self.buffer.len() < 3 {
            return Ok(());
        }

        if self.buffer[0] == SOCKS5_VERSION {
            let num_of_methods = self.buffer[1] as usize;
            let num_of_package = num_of_methods + 2;

            // 消息未接收完成
            if self.buffer.len() < num_of_package {
                return Ok(());
            }

            let methods = &self.buffer[2..num_of_package];

            let method = if self.ctx_data.as_ref().unwrap().data_ex.username.is_empty()
                && self.ctx_data.as_ref().unwrap().data_ex.password.is_empty()
            {
                // 不需要密码
                if methods.contains(&SOCKS5_AUTH_METHOD_NONE) {
                    SOCKS5_AUTH_METHOD_NONE
                } else {
                    SOCKS5_AUTH_METHOD_NOT_ACCEPTABLE
                }
            } else {
                // 密码认证
                if methods.contains(&SOCKS5_AUTH_METHOD_PASSWORD) {
                    SOCKS5_AUTH_METHOD_PASSWORD
                } else {
                    SOCKS5_AUTH_METHOD_NOT_ACCEPTABLE
                }
            };

            if method != SOCKS5_AUTH_METHOD_NOT_ACCEPTABLE {
                let response: Vec<u8> = vec![SOCKS5_VERSION, method];
                self.write_to_peer_tx
                    .as_ref()
                    .unwrap()
                    .send(WriterMessage::Send(Bytes::from(response), true))?;

                self.buffer.drain(0..num_of_package);
                self.status = if method == SOCKS5_AUTH_METHOD_NONE {
                    Status::Connect
                } else {
                    Status::Verification
                };
                return Ok(());
            }
        }

        // 无法认证
        let response: Vec<u8> = vec![SOCKS5_VERSION, SOCKS5_AUTH_METHOD_NOT_ACCEPTABLE];
        self.write_to_peer_tx
            .as_ref()
            .unwrap()
            .send(WriterMessage::Send(Bytes::from(response), true))?;
        self.write_to_peer_tx
            .as_ref()
            .unwrap()
            .send(WriterMessage::CloseDelayed(Duration::from_millis(10)))?;
        Ok(())
    }

    fn on_socks5_verification(&mut self) -> anyhow::Result<()> {
        // +----+-----+-----------+------+----------+
        // |VER | UNL |  UNM      | PWL  | PWD      |
        // +----+-----+-----------+------+----------+
        // | 1  |  1  |  Variable |  1   | Variable |
        // +----+-----+-----------+------+----------+

        if self.buffer.len() < 4 {
            return Ok(());
        }
        let ver = self.buffer[0];
        let unl: usize = self.buffer[1] as usize;
        // 读 PWL(buffer[2+unl]) 前先确保该字节已到达，避免越界 panic
        if self.buffer.len() < 2 + unl + 1 {
            return Ok(());
        }
        let pwl: usize = self.buffer[2 + unl] as usize;
        let num_of_package = unl + pwl + 3;
        // 完整认证报文需要 unl+pwl+3 字节，不足则等待后续数据，切勿越界读取
        if self.buffer.len() < num_of_package {
            return Ok(());
        }

        let unm = &self.buffer[2..(2 + unl)];
        let pwd = &self.buffer[(3 + unl)..(3 + unl + pwl)];

        // Response
        // +----+-----+
        // |VER | RET |
        // +----+-----+
        // | 1  |  1  |
        // +----+-----+
        // 0x00 表示成功，0x01 表示失败
        if unm == self.ctx_data.as_ref().unwrap().data_ex.username.as_bytes()
            && pwd == self.ctx_data.as_ref().unwrap().data_ex.password.as_bytes()
        {
            let response: Vec<u8> = vec![ver, 0x00];
            self.write_to_peer_tx
                .as_ref()
                .unwrap()
                .send(WriterMessage::Send(Bytes::from(response), true))?;

            self.buffer.drain(0..num_of_package);
            self.status = Status::Connect;
        } else {
            let response: Vec<u8> = vec![ver, 0x01];
            self.write_to_peer_tx
                .as_ref()
                .unwrap()
                .send(WriterMessage::Send(Bytes::from(response), true))?;
            self.write_to_peer_tx
                .as_ref()
                .unwrap()
                .send(WriterMessage::CloseDelayed(Duration::from_secs(1)))?;
        }

        Ok(())
    }

    async fn on_socks5_connect(&mut self) -> anyhow::Result<()> {
        // +----+-----+-------+------+----------+----------+
        // |VER | CMD |  RSV  | ATYP | DST.ADDR | DST.PORT |
        // +----+-----+-------+------+----------+----------+
        // | 1  |  1  | X'00' |  1   | Variable |    2     |
        // +----+-----+-------+------+----------+----------+
        if self.buffer.len() < 4 {
            return Ok(());
        }

        // 直接按下标读取头部 4 字节；解析成功后只消费请求，保留其后的 CONNECT 数据。
        let ver = self.buffer[0];
        let cmd = self.buffer[1];
        let rsv = self.buffer[2];
        let address_type = self.buffer[3];

        let mut support = true;
        if ver != SOCKS5_VERSION || rsv != 0x00 {
            support = false;
        }

        if support {
            match cmd {
                SOCKS5_CMD_TCP_CONNECT | SOCKS5_CMD_UDP_ASSOCIATE => {
                    // 头部已跳过 4 字节（不 drain）→ 传 &self.buffer[4..]
                    let addr_result = target_addr::read_address(&self.buffer[4..], address_type)?;

                    if let Some((mut target_addr, addr_data_len)) = addr_result {
                        let is_tcp = match cmd {
                            SOCKS5_CMD_TCP_CONNECT => true,
                            SOCKS5_CMD_UDP_ASSOCIATE => {
                                let mut addr: SocketAddr = *self.peer_addr.as_ref().unwrap();
                                addr.set_port(target_addr.port());
                                target_addr = TargetAddr::Ip(addr);
                                false
                            }
                            _ => {
                                panic!("unknown cmd:{cmd}")
                            }
                        };

                        self.ctx_data
                            .as_ref()
                            .unwrap()
                            .output
                            .send(ProxyMessage::I2oConnect(
                                self.ctx_data.as_ref().unwrap().get_session_id(),
                                InletProxyType::SOCKS5.to_u8(),
                                is_tcp,
                                self.ctx_data.as_ref().unwrap().common_data.is_compressed,
                                target_addr.to_string(),
                                self.ctx_data
                                    .as_ref()
                                    .unwrap()
                                    .common_data
                                    .encryption_method
                                    .to_string(),
                                BASE64_STANDARD.encode(
                                    self.ctx_data
                                        .as_ref()
                                        .unwrap()
                                        .common_data
                                        .encryption_key
                                        .as_slice(),
                                ),
                                self.peer_addr.as_ref().unwrap().to_string(),
                            ))
                            .await?;

                        self.target_addr = Some(target_addr);
                        // addr_data_len 是相对于 buffer[4..] 的长度
                        let tail_start = 4 + addr_data_len;
                        if is_tcp {
                            self.pending_data
                                .extend_from_slice(&self.buffer[tail_start..]);
                        }
                        self.buffer.clear();
                        self.status = Status::Connecting(is_tcp);
                    }
                    // addr_result 为 None（数据不足）时 buffer 保持不变，等待下一次数据到来
                    return Ok(());
                }
                // not support
                SOCKS5_CMD_TCP_BIND => {}
                _ => {}
            }
        }

        let response: Vec<u8> = vec![
            SOCKS5_VERSION,
            0x07, // 0x07不支持的命令
            0x00,
            0x01,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
        ];
        self.write_to_peer_tx
            .as_ref()
            .unwrap()
            .send(WriterMessage::Send(Bytes::from(response), true))?;
        self.write_to_peer_tx
            .as_ref()
            .unwrap()
            .send(WriterMessage::CloseDelayed(Duration::from_secs(1)))?;
        Ok(())
    }

    async fn on_recv_o2i_recv_data(&self, session_id: u32, data: Bytes) -> anyhow::Result<()> {
        match self.status {
            Status::RunWithTcp => {
                let data_len = data.len();
                let decoded = self
                    .ctx_data
                    .as_ref()
                    .unwrap()
                    .common_data
                    .decode_data(data)?;

                // 写入完毕回调
                let output = self.ctx_data.as_ref().unwrap().output.clone();
                let callback: SendMessageFuncType = Box::new(move || {
                    let output = output.clone();
                    Box::pin(async move {
                        let _ = output
                            .send(ProxyMessage::I2oRecvDataResult(session_id, data_len))
                            .await;
                    })
                });

                self.write_to_peer_tx
                    .as_ref()
                    .unwrap()
                    .send(WriterMessage::SendAndThen(decoded, callback))?;
            }
            _ => {
                warn!(
                    "on_recv_o2i_recv_data Socks5 error status: {:?}",
                    self.status
                );
            }
        }
        Ok(())
    }
    async fn on_recv_o2i_recv_data_from(
        &self,
        session_id: u32,
        data: Bytes,
        peer_addr: String,
    ) -> anyhow::Result<()> {
        match &self.status {
            Status::RunWithUdp(udp_socket) => {
                let data_len = data.len();
                let decoded = self
                    .ctx_data
                    .as_ref()
                    .unwrap()
                    .common_data
                    .decode_data(data)?;

                let peer_addr = TargetAddr::Ip(peer_addr.parse()?);
                let addr_bytes = peer_addr.to_be_bytes()?;

                /*
                +----+------+------+----------+----------+----------+
                |RSV | FRAG | ATYP | DST.ADDR | DST.PORT |   DATA   |
                +----+------+------+----------+----------+----------+
                | 2  |  1   |  1   | Variable |    2     | Variable |
                +----+------+------+----------+----------+----------+
                */
                let mut response: Vec<u8> =
                    Vec::with_capacity(3 + addr_bytes.len() + decoded.len());
                response.extend_from_slice(&[0x0u8, 0x0u8, 0x0u8]);
                response.extend(addr_bytes);
                response.extend_from_slice(&decoded);

                udp_socket.send(&response).await?;

                let _ = self
                    .ctx_data
                    .as_ref()
                    .unwrap()
                    .output
                    .send(ProxyMessage::I2oRecvDataResult(session_id, data_len))
                    .await;
            }
            _ => {
                warn!(
                    "on_recv_o2i_recv_data Socks5 error status: {:?}",
                    self.status
                );
            }
        }
        Ok(())
    }

    async fn on_recv_o2i_connect(&mut self, success: bool) -> anyhow::Result<()> {
        match self.status {
            Status::Connecting(is_tcp) if self.target_addr.is_some() => {
                let mut close_after_response = false;
                let mut handshake_succeeded = false;
                let response: Vec<u8> = if success {
                    if is_tcp {
                        self.status = Status::RunWithTcp;
                        handshake_succeeded = true;
                        vec![
                            SOCKS5_VERSION,
                            0x00,
                            0x00,
                            0x01,
                            0x00,
                            0x00,
                            0x00,
                            0x00,
                            0x00,
                            0x00,
                        ]
                    } else {
                        match self.udp_bind().await {
                            Ok(data) => {
                                handshake_succeeded = true;
                                data
                            }
                            Err(err) => {
                                warn!("socks5 UDP bind error: {err}");
                                close_after_response = true;
                                vec![
                                    SOCKS5_VERSION,
                                    0x04, // 0x04主机不可达
                                    0x00,
                                    0x01,
                                    0x00,
                                    0x00,
                                    0x00,
                                    0x00,
                                    0x00,
                                    0x00,
                                ]
                            }
                        }
                    }
                } else {
                    vec![
                        SOCKS5_VERSION,
                        0x04, // 0x04主机不可达
                        0x00,
                        0x01,
                        0x00,
                        0x00,
                        0x00,
                        0x00,
                        0x00,
                        0x00,
                    ]
                };
                if handshake_succeeded {
                    self.ctx_data.as_ref().unwrap().complete_handshake();
                }
                let _ = self
                    .write_to_peer_tx
                    .as_ref()
                    .unwrap()
                    .send(WriterMessage::Send(Bytes::from(response), true));
                if close_after_response {
                    let _ = self
                        .write_to_peer_tx
                        .as_ref()
                        .unwrap()
                        .send(WriterMessage::CloseDelayed(Duration::from_millis(10)));
                }
                if success && is_tcp {
                    let pending = std::mem::take(&mut self.pending_data);
                    if !pending.is_empty() {
                        let ctx_data = self.ctx_data.as_ref().unwrap();
                        let encoded = ctx_data
                            .common_data
                            .encode_data_and_limiting(Bytes::from(pending))
                            .await?;
                        ctx_data
                            .output
                            .send(ProxyMessage::I2oSendData(
                                ctx_data.get_session_id(),
                                encoded,
                            ))
                            .await?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn udp_bind(&mut self) -> anyhow::Result<Vec<u8>> {
        let socket = UdpSocket::bind("0.0.0.0:0").await?;
        udp_socket::configure(&socket);
        let expected_ip = self
            .peer_addr
            .ok_or_else(|| anyhow!("missing SOCKS5 TCP peer"))?
            .ip();
        let port = self.target_addr.as_ref().map_or(0, TargetAddr::port);
        let mut udp_peer = (port != 0).then(|| SocketAddr::new(expected_ip, port));
        // RFC 1928 允许客户端不知道自己的 UDP 端口，此时从首个合法数据包学习。
        if let Some(addr) = udp_peer {
            socket.connect(addr).await?;
        }

        let mut response_buf = vec![SOCKS5_VERSION, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00];
        response_buf.extend_from_slice(&socket.local_addr()?.port().to_be_bytes());

        let token = CancellationToken::new();
        let cloned_token = token.clone();

        let socket = Arc::new(socket);
        let socket_cloned = socket.clone();
        let output = self.ctx_data.as_ref().unwrap().output.clone();
        let write_to_peer_tx = self.write_to_peer_tx.as_ref().unwrap().clone();
        let session_id = self.ctx_data.as_ref().unwrap().get_session_id();
        let common_data = self.ctx_data.as_ref().unwrap().common_data.clone();

        tokio::spawn(async move {
            let mut read_buf = [0; 65535]; // 最大允许的UDP数据包大小
            let mut consecutive_errors: u32 = 0;
            loop {
                // 检查是否取消
                select! {
                    _ = cloned_token.cancelled() => {
                        // println!("Task cancelled, cleaning up...");
                        break;
                    }
                    result = socket.recv_from(&mut read_buf) => {
                        match result {
                            Ok((amt, addr)) => {
                                consecutive_errors = 0;
                                if addr.ip() != expected_ip || udp_peer.is_some_and(|peer| peer != addr) {
                                    continue;
                                }
                                // 校验后才固定端口，畸形数据包不能抢占关联。
                                if parse_udp_packet(&read_buf[..amt]).is_err() {
                                    continue;
                                }
                                if udp_peer.is_none() {
                                    if let Err(err) = socket.connect(addr).await {
                                        warn!("Socks5 UDP connect error: {err}");
                                        break;
                                    }
                                    udp_peer = Some(addr);
                                }
                                if let Err(err) = recv_udp_data(
                                    session_id,
                                    amt,
                                    &read_buf,
                                    &output,
                                    &common_data
                                ).await {
                                    warn!("Socks5 UDP error: {err}");
                                    break;
                                }
                            }
                            Err(err) if udp_socket::is_transient_recv_error(&err) => {
                                continue;
                            }
                            Err(err) => {
                                consecutive_errors += 1;
                                if consecutive_errors >= udp_socket::MAX_CONSECUTIVE_RECV_ERRORS {
                                    warn!("Socks5 UDP recv_from failed {consecutive_errors} times in a row, last: {err}");
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            let _ = write_to_peer_tx.send(WriterMessage::Close);
        });

        self.udp_task_cancel_token = Some(token);
        self.status = Status::RunWithUdp(socket_cloned);

        Ok(response_buf)
    }
}

#[inline]
async fn recv_udp_data(
    session_id: u32,
    amt: usize,
    buf: &[u8],
    output: &Sender<ProxyMessage>,
    common_data: &SessionCommonInfo,
) -> anyhow::Result<()> {
    // +----+------+------+----------+----------+----------+
    // |RSV | FRAG | ATYP | DST.ADDR | DST.PORT |   DATA   |
    // +----+------+------+----------+----------+----------+
    // | 2  |  1   |  1   | Variable |    2     | Variable |
    // +----+------+------+----------+----------+----------+
    let (addr, start) = parse_udp_packet(&buf[..amt])?;
    common_data.throttle(amt - start).await?;
    let data = common_data
        .encode_data_and_limiting(Bytes::copy_from_slice(&buf[start..amt]))
        .await?;

    output
        .send(ProxyMessage::I2oSendToData(
            session_id,
            data,
            addr.to_string(),
        ))
        .await?;
    Ok(())
}

fn parse_udp_packet(buf: &[u8]) -> anyhow::Result<(TargetAddr, usize)> {
    if buf.len() < 4 || buf[0] != 0 || buf[1] != 0 || buf[2] != 0 {
        return Err(anyhow!("invalid or fragmented SOCKS5 UDP packet"));
    }
    let (addr, len) = target_addr::read_address(&buf[4..], buf[3])?
        .ok_or_else(|| anyhow!("incomplete SOCKS5 UDP address"))?;
    Ok((addr, 4 + len))
}

#[cfg(test)]
mod udp_tests {
    use super::*;
    use crate::proxy::inlet::InletDataEx;
    use tokio::sync::mpsc;
    use tokio::time::timeout;

    async fn association(port: u16) -> (Socks5Context, mpsc::Receiver<ProxyMessage>, SocketAddr) {
        let (tx, rx) = mpsc::channel(16);
        let common = SessionCommonInfo::from_method_name(true, false, String::new());
        let ctx = Arc::new(ProxyContextData::new(
            InletProxyType::SOCKS5,
            String::new(),
            tx,
            common,
            Arc::new(InletDataEx::new(String::new(), String::new())),
        ));
        ctx.set_session_id(17);
        let (writer, _rx) = mpsc::unbounded_channel();
        let mut socks = Socks5Context::new();
        socks
            .on_start(ctx, "127.0.0.1:12345".parse().unwrap(), writer)
            .await
            .unwrap();
        socks.target_addr = Some(TargetAddr::Ip(SocketAddr::from(([127, 0, 0, 1], port))));
        let response = socks.udp_bind().await.unwrap();
        let port = u16::from_be_bytes([response[8], response[9]]);
        (socks, rx, SocketAddr::from(([127, 0, 0, 1], port)))
    }

    fn packet(data: &[u8]) -> Vec<u8> {
        let mut packet = vec![0, 0, 0, 1, 8, 8, 8, 8, 0, 53];
        packet.extend_from_slice(data);
        packet
    }

    #[tokio::test]
    async fn unknown_udp_port_is_learned_and_replies_reach_the_client() {
        let (socks, mut output, relay) = association(0).await;
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(&packet(b"query"), relay).await.unwrap();
        let received = timeout(Duration::from_secs(2), output.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(received, ProxyMessage::I2oSendToData(17, ref data, ref target)
            if data.as_ref() == b"query" && target == "8.8.8.8:53")
        );
        socks
            .on_recv_o2i_recv_data_from(17, Bytes::from_static(b"answer"), "8.8.8.8:53".into())
            .await
            .unwrap();
        let mut buf = [0; 128];
        let (n, _) = timeout(Duration::from_secs(2), client.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..n], packet(b"answer"));
        socks.udp_task_cancel_token.as_ref().unwrap().cancel();
    }

    #[tokio::test]
    async fn malformed_datagram_cannot_claim_an_unknown_port_and_other_ports_are_rejected() {
        let (socks, mut output, relay) = association(0).await;
        let rogue = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        rogue.send_to(&[0, 0, 1, 1], relay).await.unwrap();
        client.send_to(&packet(b"valid"), relay).await.unwrap();
        assert!(
            matches!(timeout(Duration::from_secs(2), output.recv()).await.unwrap().unwrap(),
            ProxyMessage::I2oSendToData(17, ref data, _) if data.as_ref() == b"valid")
        );
        rogue.send_to(&packet(b"other-port"), relay).await.unwrap();
        assert!(timeout(Duration::from_millis(50), output.recv())
            .await
            .is_err());
        socks.udp_task_cancel_token.as_ref().unwrap().cancel();
    }

    #[tokio::test]
    async fn known_udp_port_still_works() {
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (socks, mut output, relay) = association(client.local_addr().unwrap().port()).await;
        client.send_to(&packet(b"known"), relay).await.unwrap();
        assert!(
            matches!(timeout(Duration::from_secs(2), output.recv()).await.unwrap().unwrap(),
            ProxyMessage::I2oSendToData(17, ref data, _) if data.as_ref() == b"known")
        );
        socks.udp_task_cancel_token.as_ref().unwrap().cancel();
    }

    #[test]
    fn udp_headers_allow_empty_payloads_but_reject_reserved_bits_and_fragments() {
        assert!(parse_udp_packet(&packet(b"")).is_ok());
        let mut invalid = packet(b"x");
        invalid[2] = 1;
        assert!(parse_udp_packet(&invalid).is_err());
        invalid[2] = 0;
        invalid[0] = 1;
        assert!(parse_udp_packet(&invalid).is_err());
        assert!(parse_udp_packet(&[0, 0, 0, SOCKS5_ADDR_TYPE_DOMAIN_NAME]).is_err());
        for packet in [
            vec![0, 0, 0, SOCKS5_ADDR_TYPE_IPV4],
            vec![0, 0, 0, SOCKS5_ADDR_TYPE_IPV4, 127, 0],
            vec![0, 0, 0, SOCKS5_ADDR_TYPE_IPV6, 0, 1, 2],
            vec![0, 0, 0, SOCKS5_ADDR_TYPE_DOMAIN_NAME, 3, b'a'],
        ] {
            assert!(parse_udp_packet(&packet).is_err(), "packet={packet:?}");
        }
    }
}

#[cfg(test)]
mod handshake_tests {
    use super::*;
    use crate::proxy::inlet::InletDataEx;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn coalesced_handshake_stages_and_connect_tail_are_preserved() {
        let (output, mut output_rx) = mpsc::channel(16);
        let ctx = Arc::new(ProxyContextData::new(
            InletProxyType::SOCKS5,
            String::new(),
            output,
            SessionCommonInfo::from_method_name(true, false, String::new()),
            Arc::new(InletDataEx::new("user".into(), "pass".into())),
        ));
        let (writer, mut writer_rx) = mpsc::unbounded_channel();
        let mut socks = Socks5Context::new();
        socks
            .on_start(ctx, "127.0.0.1:12345".parse().unwrap(), writer)
            .await
            .unwrap();
        let mut input = vec![
            5,
            1,
            SOCKS5_AUTH_METHOD_PASSWORD, // greeting
            1,
            4,
            b'u',
            b's',
            b'e',
            b'r',
            4,
            b'p',
            b'a',
            b's',
            b's', // auth
            5,
            1,
            0,
            SOCKS5_ADDR_TYPE_IPV4,
            127,
            0,
            0,
            1,
            0,
            80, // CONNECT
        ];
        input.extend_from_slice(b"xy");
        socks
            .on_recv_peer_data(
                socks.ctx_data.as_ref().unwrap().clone(),
                Bytes::copy_from_slice(&input),
            )
            .await
            .unwrap();

        assert!(matches!(socks.status, Status::Connecting(true)));
        assert_eq!(socks.pending_data, b"xy");
        assert!(matches!(
            output_rx.recv().await,
            Some(ProxyMessage::I2oConnect(..))
        ));

        socks
            .on_recv_peer_data(
                socks.ctx_data.as_ref().unwrap().clone(),
                Bytes::from_static(b"z"),
            )
            .await
            .unwrap();
        socks.on_recv_o2i_connect(true).await.unwrap();
        assert!(
            matches!(writer_rx.recv().await, Some(WriterMessage::Send(data, true)) if data.as_ref() == [SOCKS5_VERSION, SOCKS5_AUTH_METHOD_PASSWORD])
        );
        assert!(matches!(
            writer_rx.recv().await,
            Some(WriterMessage::Send(data, true)) if data.as_ref() == [1, 0]
        ));
        assert!(
            matches!(writer_rx.recv().await, Some(WriterMessage::Send(data, true)) if data.as_ref()[0..2] == [SOCKS5_VERSION, 0])
        );
        assert!(
            matches!(output_rx.recv().await, Some(ProxyMessage::I2oSendData(_, data)) if data.as_ref() == b"xyz")
        );
        assert!(socks.ctx_data.as_ref().unwrap().read_deadline().is_none());
    }

    #[tokio::test]
    async fn udp_bind_failure_sends_failure_then_closes_without_completing_handshake() {
        let (output, _output_rx) = mpsc::channel(16);
        let ctx = Arc::new(ProxyContextData::new(
            InletProxyType::SOCKS5,
            String::new(),
            output,
            SessionCommonInfo::from_method_name(true, false, String::new()),
            Arc::new(InletDataEx::new(String::new(), String::new())),
        ));
        let (writer, mut writer_rx) = mpsc::unbounded_channel();
        let mut socks = Socks5Context::new();
        socks
            .on_start(ctx.clone(), "127.0.0.1:12345".parse().unwrap(), writer)
            .await
            .unwrap();

        // A missing peer address forces udp_bind() to fail after the socket bind succeeds.
        socks.status = Status::Connecting(false);
        socks.target_addr = Some(TargetAddr::Ip("127.0.0.1:0".parse().unwrap()));
        socks.peer_addr = None;
        socks.on_recv_o2i_connect(true).await.unwrap();

        assert!(matches!(
            writer_rx.recv().await,
            Some(WriterMessage::Send(data, true)) if data.as_ref() == [
                SOCKS5_VERSION, 0x04, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00
            ]
        ));
        assert!(matches!(
            writer_rx.recv().await,
            Some(WriterMessage::CloseDelayed(duration)) if duration == Duration::from_millis(10)
        ));
        assert!(ctx.read_deadline().is_some());
        assert!(matches!(socks.status, Status::Connecting(false)));
    }
}
