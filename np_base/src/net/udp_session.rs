use crate::net::session_delegate::SessionDelegate;
use crate::net::{udp_socket, WriterMessage};
use bytes::Bytes;
use log::error;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;
use tokio::select;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::sync::{broadcast, mpsc};
use tokio::time::sleep;
use tokio::time::Duration;

/// 获取当前时间戳（秒）
#[inline(always)]
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// UDP 活跃时间追踪器
///
/// 用 `AtomicU64` 替代 `Arc<RwLock<Instant>>`，消除 hot path 上的 async 锁开销。
/// UDP 每收到一个包都需要更新活跃时间戳，如果使用 async 锁会导致性能瓶颈。
#[derive(Clone)]
struct LastActiveTime(Arc<AtomicU64>);

impl LastActiveTime {
    fn new() -> Self {
        Self(Arc::new(AtomicU64::new(now_secs())))
    }

    #[inline(always)]
    fn touch(&self) {
        self.0.store(now_secs(), Ordering::Relaxed);
    }

    #[inline(always)]
    fn elapsed_secs(&self) -> u64 {
        now_secs().saturating_sub(self.0.load(Ordering::Relaxed))
    }
}

/// 背压等待：若 delegate 暂时无法处理数据，使用指数退避等待直到就绪。
async fn wait_until_ready(delegate: &dyn SessionDelegate) {
    if delegate.is_ready_for_read().await {
        return;
    }
    let mut backoff_ms = 1u64;
    loop {
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        if delegate.is_ready_for_read().await {
            break;
        }
        backoff_ms = (backoff_ms * 2).min(32);
    }
}

async fn poll_read_from_bounded_receiver(
    addr: SocketAddr,
    delegate: &mut Box<dyn SessionDelegate>,
    mut udp_recv_receiver: mpsc::Receiver<Bytes>,
    last_active: LastActiveTime,
) {
    wait_until_ready(delegate.as_ref()).await;

    while let Some(data) = udp_recv_receiver.recv().await {
        last_active.touch(); // O(1) 原子写，无锁
        if let Err(err) = delegate.on_recv_frame(data).await {
            error!("[{addr}] on_recv_frame error: {err}");
            break;
        }
    }
    udp_recv_receiver.close();
}

async fn poll_read(
    addr: SocketAddr,
    delegate: &mut Box<dyn SessionDelegate>,
    socket: Arc<UdpSocket>,
    last_active: LastActiveTime,
) {
    let mut buf = [0; 65535];
    let mut consecutive_errors: u32 = 0;
    loop {
        wait_until_ready(delegate.as_ref()).await;

        match socket.recv_from(&mut buf).await {
            // 已 connect 的 socket 在目标端口未开放时会收到 ConnectionRefused，
            // 目标可能稍后才启动，不关闭会话，由空闲超时回收。
            Err(err) if udp_socket::is_transient_recv_error(&err) => continue,
            Err(err) => {
                consecutive_errors += 1;
                if consecutive_errors >= udp_socket::MAX_CONSECUTIVE_RECV_ERRORS {
                    error!("[{addr}] UDP recv_from failed {consecutive_errors} times in a row, last: {err}");
                    break;
                }
            }
            Ok((amt, peer_addr)) => {
                consecutive_errors = 0;
                last_active.touch();
                // Bytes::copy_from_slice 只做一次内存拷贝（从内核缓冲区到用户空间已不可避免）
                let data = Bytes::copy_from_slice(&buf[..amt]);
                if let Err(err) = delegate.on_recv_frame_from(data, peer_addr).await {
                    error!("[{addr}] on_recv_frame error: {err}");
                    break;
                }
            }
        }
    }
}

async fn send_datagram(
    socket: &UdpSocket,
    data: &[u8],
    target_addr: SocketAddr,
) -> io::Result<usize> {
    match socket.peer_addr() {
        Ok(peer_addr) if peer_addr == target_addr => socket.send(data).await,
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "target address does not match connected UDP peer",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotConnected => {
            socket.send_to(data, target_addr).await
        }
        Err(error) => Err(error),
    }
}

async fn poll_write(
    addr: SocketAddr,
    mut delegate_receiver: UnboundedReceiver<WriterMessage>,
    socket: Arc<UdpSocket>,
    last_active: LastActiveTime,
) {
    while let Some(message) = delegate_receiver.recv().await {
        match message {
            WriterMessage::Close => break,
            WriterMessage::CloseDelayed(duration) => {
                sleep(duration).await;
                break;
            }
            WriterMessage::Send(data, _flush) => {
                last_active.touch();
                match send_datagram(&socket, &data, addr).await {
                    Ok(sent) if sent == data.len() => {}
                    Ok(sent) => {
                        error!("[{addr}] UDP send_to sent {sent} of {} bytes", data.len());
                        break;
                    }
                    Err(error) => {
                        error!("[{addr}] Error when udp socket send_to {:?}", error);
                        break;
                    }
                }
            }
            WriterMessage::SendTo(data, target_addr) => {
                last_active.touch();
                match send_datagram(&socket, &data, target_addr).await {
                    Ok(sent) if sent == data.len() => {}
                    Ok(sent) => {
                        error!("[{addr}] UDP send_to sent {sent} of {} bytes", data.len());
                        break;
                    }
                    Err(error) => {
                        error!("[{addr}] Error when udp socket send_to {:?}", error);
                        break;
                    }
                }
            }
            WriterMessage::SendAndThen(data, callback) => {
                last_active.touch();
                match send_datagram(&socket, &data, addr).await {
                    Ok(sent) if sent == data.len() => callback().await,
                    Ok(sent) => {
                        error!("[{addr}] UDP send_to sent {sent} of {} bytes", data.len());
                        break;
                    }
                    Err(error) => {
                        error!("[{addr}] Error when udp socket send_to {:?}", error);
                        break;
                    }
                }
            }
            WriterMessage::SendToAndThen(data, target_addr, callback) => {
                last_active.touch();
                match send_datagram(&socket, &data, target_addr).await {
                    Ok(sent) if sent == data.len() => callback().await,
                    Ok(sent) => {
                        error!("[{addr}] UDP send_to sent {sent} of {} bytes", data.len());
                        break;
                    }
                    Err(error) => {
                        error!("[{addr}] Error when udp socket send_to {:?}", error);
                        break;
                    }
                }
            }
            WriterMessage::Flush => {}
        }
    }

    delegate_receiver.close();
}

/// 超时检测：每秒检查一次，超过 10s 无活动则返回
async fn poll_timeout(last_active: LastActiveTime) {
    const TIMEOUT_SECS: u64 = 10;
    loop {
        sleep(Duration::from_secs(1)).await;
        if last_active.elapsed_secs() > TIMEOUT_SECS {
            break;
        }
    }
}

/// run UDP session
pub async fn run(
    session_id: u32,
    addr: SocketAddr,
    mut delegate: Box<dyn SessionDelegate>,
    udp_recv_receiver: Option<mpsc::Receiver<Bytes>>,
    mut shutdown_receiver: broadcast::Receiver<()>,
    socket: Arc<UdpSocket>,
) {
    let (delegate_sender, delegate_receiver) = unbounded_channel::<WriterMessage>();

    if let Err(err) = delegate
        .on_session_start(session_id, &addr, delegate_sender)
        .await
    {
        error!("on_session_start error:{err}");
        if let Err(close_err) = delegate.on_session_close().await {
            error!("[{addr}] on_session_close after start error:{close_err}");
        }
        return;
    }

    let last_active = LastActiveTime::new();

    if let Some(udp_recv_receiver) = udp_recv_receiver {
        select! {
            _ = poll_read_from_bounded_receiver(addr, &mut delegate, udp_recv_receiver, last_active.clone()) => {},
            _ = poll_write(addr, delegate_receiver, socket, last_active.clone()) => {},
            _ = poll_timeout(last_active) => {},
            _ = shutdown_receiver.recv() => {}
        }
    } else {
        select! {
            _ = poll_read(addr, &mut delegate, socket.clone(), last_active.clone()) => {},
            _ = poll_write(addr, delegate_receiver, socket, last_active.clone()) => {},
            _ = poll_timeout(last_active) => {},
            _ = shutdown_receiver.recv() => {}
        }
    }

    if let Err(err) = delegate.on_session_close().await {
        error!("[{addr}] on_session_close error:{err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn send_uses_connected_udp_peer() {
        let receiver = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sender = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let target = receiver.local_addr().unwrap();
        sender.connect(target).await.unwrap();
        let (writer, writer_rx) = unbounded_channel();
        let task = tokio::spawn(poll_write(target, writer_rx, sender, LastActiveTime::new()));

        writer
            .send(WriterMessage::Send(
                Bytes::from_static(b"connected send"),
                true,
            ))
            .unwrap();
        let mut payload = [0u8; 32];
        let (received_len, _) =
            tokio::time::timeout(Duration::from_secs(1), receiver.recv_from(&mut payload))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(&payload[..received_len], b"connected send");

        writer.send(WriterMessage::Close).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn send_and_then_uses_connected_udp_peer() {
        let receiver = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sender = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let target = receiver.local_addr().unwrap();
        sender.connect(target).await.unwrap();
        let (writer, writer_rx) = unbounded_channel();
        let (callback_tx, mut callback_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(poll_write(target, writer_rx, sender, LastActiveTime::new()));
        let callback: crate::net::SendMessageFuncType = Box::new(move || {
            let callback_tx = callback_tx.clone();
            Box::pin(async move {
                let _ = callback_tx.send(());
            })
        });

        writer
            .send(WriterMessage::SendAndThen(
                Bytes::from_static(b"connected callback send"),
                callback,
            ))
            .unwrap();
        let mut payload = [0u8; 32];
        let (received_len, _) =
            tokio::time::timeout(Duration::from_secs(1), receiver.recv_from(&mut payload))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(&payload[..received_len], b"connected callback send");
        tokio::time::timeout(Duration::from_secs(1), callback_rx.recv())
            .await
            .unwrap()
            .unwrap();

        writer.send(WriterMessage::Close).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn send_to_sends_to_requested_target_on_unconnected_socket() {
        let receiver = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sender = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let target = receiver.local_addr().unwrap();
        let (writer, writer_rx) = unbounded_channel();
        let task = tokio::spawn(poll_write(target, writer_rx, sender, LastActiveTime::new()));

        writer
            .send(WriterMessage::SendTo(
                Bytes::from_static(b"unconnected sendto"),
                target,
            ))
            .unwrap();
        let mut payload = [0u8; 32];
        let (received_len, _) =
            tokio::time::timeout(Duration::from_secs(1), receiver.recv_from(&mut payload))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(&payload[..received_len], b"unconnected sendto");

        writer.send(WriterMessage::Close).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn send_to_and_then_rejects_different_connected_peer_without_callback() {
        let receiver = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let other_receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sender = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let target = receiver.local_addr().unwrap();
        sender.connect(target).await.unwrap();
        let (writer, writer_rx) = unbounded_channel();
        let (callback_tx, mut callback_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(poll_write(target, writer_rx, sender, LastActiveTime::new()));
        let callback: crate::net::SendMessageFuncType = Box::new(move || {
            let callback_tx = callback_tx.clone();
            Box::pin(async move {
                let _ = callback_tx.send(());
            })
        });

        writer
            .send(WriterMessage::SendToAndThen(
                Bytes::from_static(b"must not be sent"),
                other_receiver.local_addr().unwrap(),
                callback,
            ))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(callback_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn send_to_callback_runs_after_empty_datagram_is_sent() {
        let receiver = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sender = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let target = receiver.local_addr().unwrap();
        let (writer, writer_rx) = unbounded_channel();
        let (callback_tx, mut callback_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(poll_write(target, writer_rx, sender, LastActiveTime::new()));

        let callback: crate::net::SendMessageFuncType = Box::new(move || {
            let callback_tx = callback_tx.clone();
            Box::pin(async move {
                let _ = callback_tx.send(());
            })
        });
        writer
            .send(WriterMessage::SendToAndThen(Bytes::new(), target, callback))
            .unwrap();

        let mut payload = [0u8; 1];
        let (received_len, source) =
            tokio::time::timeout(Duration::from_secs(1), receiver.recv_from(&mut payload))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(received_len, 0);
        assert_ne!(source.port(), 0);
        tokio::time::timeout(Duration::from_secs(1), callback_rx.recv())
            .await
            .unwrap()
            .unwrap();

        writer.send(WriterMessage::Close).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }
}
