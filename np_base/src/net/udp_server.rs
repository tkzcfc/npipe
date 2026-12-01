use crate::net::limit::try_acquire_connection;
use crate::net::session_delegate::CreateSessionDelegateCallback;
use crate::net::{net_session, udp_session, udp_socket};
use bytes::Bytes;
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use log::{debug, error, info, trace, warn};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::select;
use tokio::sync::{broadcast, mpsc};

/// UDP 服务器
///
/// 优化说明:
/// - 用 `DashMap` 替代 `Mutex<HashMap>`，消除全局锁竞争
/// - 用 `Bytes` 替代 `Vec<u8>`，避免数据拷贝
pub async fn run_server(
    socket: UdpSocket,
    on_create_session_delegate_callback: CreateSessionDelegateCallback,
    shutdown: impl Future,
) {
    let (notify_shutdown, receiver_shutdown) = broadcast::channel::<()>(1);
    let (shutdown_complete_tx, mut shutdown_complete_rx) = mpsc::channel::<()>(1);

    let recv_task = async {
        let session_map: Arc<DashMap<SocketAddr, mpsc::Sender<Bytes>>> = Arc::new(DashMap::new());
        let mut buf = [0u8; 65535];
        let socket = Arc::new(socket);
        let mut consecutive_errors: u32 = 0;

        loop {
            let (amt, addr) = match socket.recv_from(&mut buf).await {
                Ok(v) => {
                    consecutive_errors = 0;
                    v
                }
                // ICMP 反馈（如 Windows 的 WSAECONNRESET）一次事件只报一次，
                // 直接继续即可；这里等待会拖慢所有会话的收包。
                Err(e) if udp_socket::is_transient_recv_error(&e) => {
                    trace!("UDP recv_from transient error: {e}");
                    continue;
                }
                Err(e) => {
                    consecutive_errors += 1;
                    if consecutive_errors >= udp_socket::MAX_CONSECUTIVE_RECV_ERRORS {
                        error!("UDP recv_from failed {consecutive_errors} times in a row, last: {e}, exiting recv loop");
                        break;
                    }
                    warn!("UDP recv_from error ({consecutive_errors}): {e}");
                    continue;
                }
            };

            let received_data = Bytes::copy_from_slice(&buf[..amt]);

            let sender = match session_map.entry(addr) {
                Entry::Occupied(entry) => entry.get().clone(),
                Entry::Vacant(entry) => {
                    let Some(permit) = try_acquire_connection() else {
                        debug!("UDP session limit reached, dropping packet from {addr}");
                        continue;
                    };
                    let session_id = net_session::create_session_id();
                    let delegate = on_create_session_delegate_callback();
                    let shutdown = receiver_shutdown.resubscribe();
                    let shutdown_complete = shutdown_complete_tx.clone();
                    let socket_cloned = socket.clone();
                    let (udp_recv_sender, udp_recv_receiver) = mpsc::channel::<Bytes>(128);
                    let session_map_cloned = session_map.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        trace!("UDP Server new connection: {addr}, session_id: {session_id}");
                        udp_session::run(
                            session_id,
                            addr,
                            delegate,
                            Some(udp_recv_receiver),
                            shutdown,
                            socket_cloned,
                        )
                        .await;
                        session_map_cloned.remove(&addr);
                        trace!("UDP Server disconnect: {addr}");
                        drop(shutdown_complete);
                    });
                    entry.insert(udp_recv_sender.clone());
                    udp_recv_sender
                }
            };

            match sender.try_send(received_data) {
                Ok(_) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // 通道已满：符合 UDP 丢包特性，warn 级别记录，不阻塞接收循环
                    warn!("UDP backpressure drop (channel full), addr: {addr}");
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    // 会话正在关闭，session_map 尚未清理，忽略即可
                    trace!("UDP send to closed session, addr: {addr}");
                }
            }
        }
    };

    select! {
        _ = recv_task => {},
        _ = shutdown => { info!("UDP Server shutting down"); }
    }

    drop(notify_shutdown);
    drop(shutdown_complete_tx);

    let wait_task = async {
        let _ = shutdown_complete_rx.recv().await;
    };

    if tokio::time::timeout(Duration::from_secs(60), wait_task)
        .await
        .is_err()
    {
        error!("UDP Server exit timeout, forced exit");
    }

    info!("UDP Server shutdown finish");
}
