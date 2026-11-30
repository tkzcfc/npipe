use crate::net::{SendMessageFuncType, WriterMessage};
use crate::proxy::inlet::InletProxyType;
use crate::proxy::proxy_context::{ProxyContext, ProxyContextData};
use crate::proxy::ProxyMessage;
use anyhow::anyhow;
use async_trait::async_trait;
use base64::prelude::BASE64_STANDARD;
use base64::Engine;
use bytes::Bytes;
use log::error;
use std::collections::HashSet;
use std::fmt::Write as FmtWrite;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;

enum Status {
    Free,
    Connecting,
    Running,
    Invalid,
}

pub struct HttpContext {
    status: Status,
    cache_data: Vec<u8>,
    pending_data: Vec<u8>,
    write_to_peer_tx: Option<UnboundedSender<WriterMessage>>,
    peer_addr: Option<SocketAddr>,
    ctx_data: Option<Arc<ProxyContextData>>,
    is_connect_method: bool,
}

const PROXY_AUTH_HEADER: &str = "Proxy-Authorization";
const PROXY_AUTH_REQUIRED_RESPONSE: &[u8] = b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"Proxy\"\r\n\r\n";
const BAD_GATEWAY_HEADER: &[u8] =
    b"HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n";
const MAX_HTTP_HANDSHAKE: usize = 64 * 1024;
#[async_trait]
impl ProxyContext for HttpContext {
    async fn on_start(
        &mut self,
        ctx_data: Arc<ProxyContextData>,
        peer_addr: SocketAddr,
        write_to_peer_tx: UnboundedSender<WriterMessage>,
    ) -> anyhow::Result<()> {
        self.write_to_peer_tx = Some(write_to_peer_tx);
        self.peer_addr = Some(peer_addr);
        self.ctx_data = Some(ctx_data);
        Ok(())
    }

    async fn on_recv_peer_data(
        &mut self,
        ctx_data: Arc<ProxyContextData>,
        data: Bytes,
    ) -> anyhow::Result<()> {
        match self.status {
            Status::Free => {
                if self.cache_data.len().saturating_add(data.len()) > MAX_HTTP_HANDSHAKE {
                    self.status = Status::Invalid;
                    return Err(anyhow!("http handshake exceeds {MAX_HTTP_HANDSHAKE} bytes"));
                }
                self.cache_data.extend_from_slice(&data);

                let mut headers = [httparse::EMPTY_HEADER; 64];
                let mut req = httparse::Request::new(&mut headers);
                let res: httparse::Status<usize> = req.parse(&self.cache_data)?;

                match res {
                    httparse::Status::Partial => {
                        // 继续接收数据
                        return Ok(());
                    }
                    httparse::Status::Complete(head_size) => {
                        if !http_authorization(&ctx_data, &req)? {
                            self.status = Status::Invalid;
                            self.send_and_close(PROXY_AUTH_REQUIRED_RESPONSE.to_vec())
                                .await?;
                            return Ok(());
                        }

                        // let method = req.method.ok_or_else(|| anyhow!("parse http method error"))?.to_string();
                        let mut path = req
                            .path
                            .ok_or_else(|| anyhow!("parse http path error"))?
                            .to_string();

                        // 如果输入没有协议，先添加一个假的协议以便解析
                        if !path.starts_with("http://") && !path.starts_with("https://") {
                            path = format!("http://{}", path);
                        }

                        let url =
                            url::Url::parse(&path).map_err(|_| anyhow!("parse http path error"))?;

                        if req.method == Some("CONNECT") {
                            self.is_connect_method = true;
                            self.pending_data
                                .extend_from_slice(&self.cache_data[head_size..]);
                            let response = format!(
                                "HTTP/1.1 200 Connection Established\r\nProxy-Agent: npipe/{}\r\n\r\n",
                                format_httparse_request_version(req.version)
                            );
                            self.cache_data = response.into_bytes();
                        } else {
                            // 修改header
                            let proxy_headers: HashSet<&'static [u8]> = HashSet::from([
                                // b"proxy-connection".as_slice(),
                                // b"proxy-authenticate".as_slice(),
                                // b"proxy-authorization".as_slice(),
                                b"forwarded".as_slice(),
                                b"x-forwarded-for".as_slice(),
                                b"x-forwarded-host".as_slice(),
                                b"x-forwarded-proto".as_slice(),
                                b"via".as_slice(),
                                // b"connection".as_slice(), // 有时也需要移除
                            ]);

                            let mut headers_vec: Vec<_> = req.headers.to_vec();
                            headers_vec.retain(|header| {
                                let binding = header.name.to_ascii_lowercase();
                                let name = binding.as_bytes();
                                !proxy_headers.contains(name) && !name.starts_with(b"proxy-")
                            });
                            req.headers = &mut *headers_vec;

                            let mut new_data = format_httparse_request(&req).into_bytes();
                            new_data.extend_from_slice(&self.cache_data[head_size..]);
                            self.cache_data = new_data;
                        }

                        let host = url
                            .host_str()
                            .ok_or_else(|| anyhow!("parse http host error"))?;

                        let port = url
                            .port_or_known_default()
                            .ok_or_else(|| anyhow!("parse http port error"))?;

                        self.status = Status::Connecting;
                        // println!("connect: {}:{}", host, port);

                        // 发送连接请求
                        ctx_data
                            .output
                            .send(ProxyMessage::I2oConnect(
                                ctx_data.get_session_id(),
                                InletProxyType::HTTP.to_u8(),
                                true,
                                ctx_data.common_data.is_compressed,
                                format!("{}:{}", host, port),
                                ctx_data.common_data.encryption_method.to_string(),
                                BASE64_STANDARD
                                    .encode(ctx_data.common_data.encryption_key.as_slice()),
                                self.peer_addr.as_ref().unwrap().to_string(),
                            ))
                            .await?;
                    }
                }
            }
            Status::Invalid => {}
            Status::Connecting => {
                if self.pending_data.len().saturating_add(data.len()) > MAX_HTTP_HANDSHAKE {
                    self.status = Status::Invalid;
                    return Err(anyhow!(
                        "http pending data exceeds {MAX_HTTP_HANDSHAKE} bytes"
                    ));
                }
                self.pending_data.extend_from_slice(&data);
            }
            Status::Running => {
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
        }

        Ok(())
    }

    async fn on_recv_proxy_message(&mut self, proxy_message: ProxyMessage) -> anyhow::Result<()> {
        match proxy_message {
            ProxyMessage::O2iConnect(_session_id, success, error_msg) => {
                if success {
                    self.status = Status::Running;
                    self.ctx_data.as_ref().unwrap().complete_handshake();
                    if self.is_connect_method {
                        // mem::take: O(1) 转移所有权，不拷贝数据
                        self.write_to_peer_tx
                            .as_ref()
                            .unwrap()
                            .send(WriterMessage::Send(
                                Bytes::from(std::mem::take(&mut self.cache_data)),
                                true,
                            ))?;
                    } else {
                        let data = self
                            .ctx_data
                            .as_ref()
                            .unwrap()
                            .common_data
                            // mem::take 是 O(1)，Bytes::from(Vec) 也是 O(1)，合计零拷贝
                            .encode_data_and_limiting(Bytes::from(std::mem::take(
                                &mut self.cache_data,
                            )))
                            .await?;
                        self.ctx_data
                            .as_ref()
                            .unwrap()
                            .output
                            .send(ProxyMessage::I2oSendData(
                                self.ctx_data.as_ref().unwrap().get_session_id(),
                                data,
                            ))
                            .await?;
                    }
                    let pending = std::mem::take(&mut self.pending_data);
                    if !pending.is_empty() {
                        let data = self
                            .ctx_data
                            .as_ref()
                            .unwrap()
                            .common_data
                            .encode_data_and_limiting(Bytes::from(pending))
                            .await?;
                        self.ctx_data
                            .as_ref()
                            .unwrap()
                            .output
                            .send(ProxyMessage::I2oSendData(
                                self.ctx_data.as_ref().unwrap().get_session_id(),
                                data,
                            ))
                            .await?;
                    }
                    // mem::take 已经将 cache_data 置为空 Vec，无需再 clear/shrink
                } else {
                    error!("http proxy connect error: {error_msg}");
                    self.status = Status::Invalid;

                    let mut response = BAD_GATEWAY_HEADER.to_vec();
                    response.extend_from_slice(
                        format!(
                            "<html><body>\
                            <h1>502 Bad Gateway</h1>\
                            <p>Proxy connection failed: {}</p>\
                            </body></html>",
                            error_msg
                        )
                        .as_bytes(),
                    );
                    self.send_and_close(response).await?;
                }
            }
            ProxyMessage::O2iRecvData(session_id, data) => {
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

    fn is_ready_for_read(&self) -> bool {
        match &self.status {
            Status::Invalid => false,
            // CONNECT may receive tunnel bytes before the upstream connect finishes;
            // plain HTTP requests instead rely on TCP backpressure until then.
            Status::Connecting => self.is_connect_method,
            Status::Free | Status::Running => true,
        }
    }
}

impl HttpContext {
    pub fn new() -> Self {
        Self {
            status: Status::Free,
            cache_data: Vec::new(),
            pending_data: Vec::new(),
            write_to_peer_tx: None,
            peer_addr: None,
            ctx_data: None,
            is_connect_method: false,
        }
    }

    async fn send_and_close(&self, data: Vec<u8>) -> anyhow::Result<()> {
        self.write_to_peer_tx
            .as_ref()
            .unwrap()
            .send(WriterMessage::Send(Bytes::from(data), true))?;
        self.write_to_peer_tx
            .as_ref()
            .unwrap()
            .send(WriterMessage::CloseDelayed(Duration::from_secs(1)))?;
        Ok(())
    }
}

fn http_authorization(
    ctx_data: &Arc<ProxyContextData>,
    request: &httparse::Request,
) -> anyhow::Result<bool> {
    let username = &ctx_data.data_ex.username;
    let password = &ctx_data.data_ex.password;

    if username.is_empty() && password.is_empty() {
        return Ok(true);
    }

    if let Some(header) = request
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(PROXY_AUTH_HEADER))
    {
        return Ok(basic_credentials_match(username, password, header.value));
    }
    Ok(false)
}

fn basic_credentials_match(username: &str, password: &str, value: &[u8]) -> bool {
    let Ok(value) = std::str::from_utf8(value) else {
        return false;
    };
    let Some((scheme, credential)) = value.trim().split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("Basic") {
        return false;
    }
    let Ok(decoded) = BASE64_STANDARD.decode(credential.trim()) else {
        return false;
    };
    let Ok(decoded) = std::str::from_utf8(&decoded) else {
        return false;
    };
    decoded
        .split_once(':')
        .is_some_and(|(user, pass)| user == username && pass == password)
}

#[cfg(test)]
mod auth_tests {
    use super::*;
    use crate::proxy::{
        common::SessionCommonInfo,
        inlet::{InletDataEx, InletProxyType},
    };

    #[test]
    fn basic_auth_accepts_lowercase_header_and_colon_in_password() {
        let (tx, _) = tokio::sync::mpsc::channel(1);
        let context = Arc::new(ProxyContextData::new(
            InletProxyType::HTTP,
            String::new(),
            tx,
            SessionCommonInfo::from_method_name(true, false, String::new()),
            Arc::new(InletDataEx::new("user".into(), "a:b".into())),
        ));
        let encoded = BASE64_STANDARD.encode("user:a:b");
        let data = format!(
            "GET http://example.com/ HTTP/1.1\r\nproxy-authorization: basic {encoded}\r\n\r\n"
        );
        let mut headers = [httparse::EMPTY_HEADER; 4];
        let mut request = httparse::Request::new(&mut headers);
        request.parse(data.as_bytes()).unwrap();
        assert!(http_authorization(&context, &request).unwrap());
        assert!(!basic_credentials_match(
            "user",
            "wrong",
            format!("Basic {encoded}").as_bytes()
        ));
        assert!(!basic_credentials_match("user", "a:b", b"Basic invalid!"));
    }

    #[test]
    fn partially_configured_credentials_do_not_disable_authentication() {
        for (username, password) in [("user", ""), ("", "password"), ("", "")] {
            let (tx, _) = tokio::sync::mpsc::channel(1);
            let context = Arc::new(ProxyContextData::new(
                InletProxyType::HTTP,
                String::new(),
                tx,
                SessionCommonInfo::from_method_name(true, false, String::new()),
                Arc::new(InletDataEx::new(username.into(), password.into())),
            ));
            let mut headers = [];
            let request = httparse::Request::new(&mut headers);
            assert_eq!(
                http_authorization(&context, &request).unwrap(),
                username.is_empty() && password.is_empty()
            );
            let credential = format!(
                "Basic {}",
                BASE64_STANDARD.encode(format!("{username}:{password}"))
            );
            assert!(basic_credentials_match(
                username,
                password,
                credential.as_bytes()
            ));
        }
    }
}

#[cfg(test)]
mod tunnel_tests {
    use super::*;
    use crate::proxy::{
        common::SessionCommonInfo,
        inlet::{InletDataEx, InletProxyType},
    };
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn connect_tail_is_forwarded_once_after_success_response() {
        let (output, mut output_rx) = mpsc::channel(8);
        let ctx = Arc::new(ProxyContextData::new(
            InletProxyType::HTTP,
            String::new(),
            output,
            SessionCommonInfo::from_method_name(true, false, String::new()),
            Arc::new(InletDataEx::new(String::new(), String::new())),
        ));
        ctx.set_session_id(9);
        let (writer, mut writer_rx) = mpsc::unbounded_channel();
        let mut http = HttpContext::new();
        http.on_start(ctx.clone(), "127.0.0.1:12345".parse().unwrap(), writer)
            .await
            .unwrap();

        let mut request =
            b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n".to_vec();
        request.extend_from_slice(b"early\0payload");
        http.on_recv_peer_data(ctx.clone(), Bytes::from(request))
            .await
            .unwrap();
        assert!(http.is_ready_for_read());
        assert!(matches!(
            output_rx.recv().await,
            Some(ProxyMessage::I2oConnect(..))
        ));
        http.on_recv_proxy_message(ProxyMessage::O2iConnect(9, true, String::new()))
            .await
            .unwrap();

        assert!(
            matches!(writer_rx.recv().await, Some(WriterMessage::Send(data, true)) if data.starts_with(b"HTTP/1.1 200 Connection Established\r\n"))
        );
        assert!(
            matches!(output_rx.recv().await, Some(ProxyMessage::I2oSendData(9, data)) if data.as_ref() == b"early\0payload")
        );
        assert_eq!(ctx.read_deadline(), None);

        http.on_recv_peer_data(ctx, Bytes::from_static(b"later"))
            .await
            .unwrap();
        assert!(
            matches!(output_rx.recv().await, Some(ProxyMessage::I2oSendData(9, data)) if data.as_ref() == b"later")
        );
        assert!(output_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn large_plain_request_body_waits_for_upstream_connect() {
        const BODY_LEN: usize = 128 * 1024;
        const INITIAL_BODY_LEN: usize = 4096;
        const READ_CHUNK: usize = 8192;

        let (output, mut output_rx) = mpsc::channel(32);
        let ctx = Arc::new(ProxyContextData::new(
            InletProxyType::HTTP,
            String::new(),
            output,
            SessionCommonInfo::from_method_name(true, false, String::new()),
            Arc::new(InletDataEx::new(String::new(), String::new())),
        ));
        ctx.set_session_id(10);
        let (writer, _writer_rx) = mpsc::unbounded_channel();
        let mut http = HttpContext::new();
        http.on_start(ctx.clone(), "127.0.0.1:12345".parse().unwrap(), writer)
            .await
            .unwrap();

        let body: Vec<u8> = (0..BODY_LEN).map(|index| (index % 251) as u8).collect();
        let mut request = format!(
            "POST http://example.com/upload HTTP/1.1\r\nHost: example.com\r\nContent-Length: {BODY_LEN}\r\n\r\n"
        )
        .into_bytes();
        request.extend_from_slice(&body[..INITIAL_BODY_LEN]);
        http.on_recv_peer_data(ctx.clone(), Bytes::from(request))
            .await
            .unwrap();
        assert!(matches!(
            output_rx.recv().await,
            Some(ProxyMessage::I2oConnect(..))
        ));

        // A stalled upstream must stop socket reads rather than accumulating the
        // request body in the capped pending_data buffer.
        assert!(!http.is_ready_for_read());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!http.is_ready_for_read());
        http.on_recv_proxy_message(ProxyMessage::O2iConnect(10, true, String::new()))
            .await
            .unwrap();
        assert!(http.is_ready_for_read());

        let mut forwarded = Vec::with_capacity(BODY_LEN + 128);
        match output_rx.recv().await {
            Some(ProxyMessage::I2oSendData(10, data)) => forwarded.extend_from_slice(&data),
            _ => panic!("expected initial request data"),
        }

        // Bytes still waiting in the peer socket are read once the connect completes.
        for chunk in body[INITIAL_BODY_LEN..].chunks(READ_CHUNK) {
            http.on_recv_peer_data(ctx.clone(), Bytes::copy_from_slice(chunk))
                .await
                .unwrap();
            match output_rx.recv().await {
                Some(ProxyMessage::I2oSendData(10, data)) => forwarded.extend_from_slice(&data),
                _ => panic!("expected forwarded request body"),
            }
        }

        let body_start = forwarded
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("forwarded request has complete headers")
            + 4;
        assert_eq!(&forwarded[body_start..], body.as_slice());
        assert!(output_rx.try_recv().is_err());
    }
}

fn format_httparse_request_version(version: Option<u8>) -> &'static str {
    match version {
        Some(0) => "HTTP/1.0",
        Some(1) => "HTTP/1.1",
        Some(2) => "HTTP/2", // 注意：HTTP/2 通常不适用文本格式化
        Some(3) => "HTTP/3", // 注意：HTTP/3 使用 QUIC，非文本协议
        _ => "HTTP/1.1",     // 默认
    }
}

fn format_httparse_request(req: &httparse::Request) -> String {
    let version = format_httparse_request_version(req.version);

    // 预估容量：请求行约 64B + 每个头约 40B，减少 realloc 次数
    let estimated = 64 + req.headers.len() * 40 + 2;
    let mut result = String::with_capacity(estimated);

    // 请求行直接写入，避免中间 String 分配
    let _ = write!(
        result,
        "{} {} {}\r\n",
        req.method.unwrap_or("GET"),
        req.path.unwrap_or("/"),
        version
    );

    // 每个头用 write! 直接追加，消除原来 &format!(...) 的 N 次临时堆分配
    for h in req.headers.iter() {
        let name = std::str::from_utf8(h.name.as_bytes()).unwrap_or("");
        let value = std::str::from_utf8(h.value).unwrap_or("");
        let _ = write!(result, "{}: {}\r\n", name, value);
    }
    result.push_str("\r\n");
    result
}
