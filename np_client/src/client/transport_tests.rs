use super::*;
use tokio::io::{duplex, AsyncReadExt, DuplexStream};

struct Harness {
    transport: ClientTransport<DuplexStream>,
    cleanup: tokio::task::JoinHandle<()>,
    events: mpsc::UnboundedReceiver<TransportEvent>,
    _control_peer: DuplexStream,
}

impl Harness {
    async fn new(connector: ForwardConnector<DuplexStream>, max: u32, min: u32) -> Self {
        let (control, peer) = duplex(8192);
        let (_, writer) = tokio::io::split(control);
        let (tx, events) = mpsc::unbounded_channel();
        let (transport, cleanup) =
            ClientTransport::new(Arc::new(Mutex::new(writer)), connector, tx, min);
        transport
            .configure_from_login("test-token".into(), max, min, 60, false)
            .await;
        Self {
            transport,
            cleanup,
            events,
            _control_peer: peer,
        }
    }

    fn insert_path(
        &self,
        id: u64,
        capacity: usize,
    ) -> (Arc<PooledForwardPath<DuplexStream>>, DuplexStream) {
        let (stream, peer) = duplex(capacity);
        let (_, writer) = tokio::io::split(stream);
        let path = Arc::new(PooledForwardPath {
            connection_id: id,
            writer: Arc::new(Mutex::new(writer)),
            active_sessions: AtomicUsize::new(0),
            inflight_bytes: AtomicUsize::new(0),
            last_used_secs: AtomicU64::new(now_secs()),
            last_recv_secs: Arc::new(AtomicU64::new(now_secs())),
            closed: AtomicBool::new(false),
            read_task: StdMutex::new(None),
        });
        self.transport.state.forward_paths.insert(id, path.clone());
        (path, peer)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.transport.request_shutdown();
        self.cleanup.abort();
    }
}

fn key(tunnel_id: u32, session_id: u32) -> ProxySessionKey {
    ProxySessionKey {
        tunnel_id,
        session_id,
    }
}

fn data(key: ProxySessionKey, len: usize) -> MessageType {
    MessageType::GenericI2oSendData(generic::I2oSendData {
        tunnel_id: key.tunnel_id,
        session_id: key.session_id,
        data: vec![42; len],
    })
}

fn failing_connector(attempts: Arc<AtomicUsize>) -> ForwardConnector<DuplexStream> {
    Arc::new(move || {
        attempts.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { anyhow::bail!("injected connect failure") })
    })
}

#[tokio::test]
async fn negotiated_path_retirement_is_synchronized_over_control_without_echoes() {
    let mut h = Harness::new(failing_connector(Arc::new(AtomicUsize::new(0))), 4, 2).await;
    h.transport
        .configure_from_login("token".into(), 4, 2, 60, true)
        .await;
    let (_path1, _peer1) = h.insert_path(1, 8192);
    let (_path2, _peer2) = h.insert_path(2, 8192);
    h.transport.state.remove_forward_path(1, "idle").await;

    let mut header = [0; 5];
    h._control_peer.read_exact(&mut header).await.unwrap();
    assert_eq!(header[0], 33);
    let mut frame = vec![0; u32::from_be_bytes(header[1..5].try_into().unwrap()) as usize];
    h._control_peer.read_exact(&mut frame).await.unwrap();
    let message_id = u32::from_be_bytes(frame[4..8].try_into().unwrap());
    assert!(
        matches!(np_proto::message_map::decode_message(message_id, &frame[8..]).unwrap(),
        MessageType::GenericTransportClosedNtf(msg) if msg.connection_id == 1)
    );

    // 同时回收不同路径时，双方能同步到空池，再由预热任务补足，而非各持有不同的“最小池”。
    h.transport.peer_closed_path(2, "peer idle").await;
    h.transport.peer_closed_path(1, "crossed close").await;
    assert!(h.transport.state.forward_paths.is_empty());
    assert!(
        timeout(Duration::from_millis(20), h._control_peer.read_u8())
            .await
            .is_err(),
        "a peer close must not produce a close-notification loop"
    );
}

#[tokio::test]
async fn legacy_peers_never_receive_new_path_retirement_messages() {
    let mut h = Harness::new(failing_connector(Arc::new(AtomicUsize::new(0))), 4, 0).await;
    let (_path1, _peer1) = h.insert_path(1, 8192);
    let (_path2, _peer2) = h.insert_path(2, 8192);
    h.transport.state.remove_forward_path(1, "idle").await;
    h.transport.peer_closed_path(2, "not negotiated").await;
    assert!(h.transport.state.forward_paths.contains_key(&2));
    assert!(
        timeout(Duration::from_millis(20), h._control_peer.read_u8())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn healthy_paths_keep_serving_when_background_expansion_fails() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let h = Harness::new(failing_connector(attempts.clone()), 16, 4).await;
    let (path, mut peer) = h.insert_path(1, 8192);
    h.transport
        .send_proxy_message(0, &data(key(1, 1), 3))
        .await
        .unwrap();
    assert_eq!(
        attempts.load(Ordering::Relaxed),
        0,
        "use the idle prewarmed path first"
    );
    h.transport
        .send_proxy_message(0, &data(key(1, 2), 3))
        .await
        .unwrap();
    tokio::task::yield_now().await;
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    assert_eq!(path.active_sessions.load(Ordering::Relaxed), 2);
    let mut bytes = [0; 256];
    assert!(peer.read(&mut bytes).await.unwrap() > 0);
    assert!(h.transport.state.failed_sessions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn pending_expansion_does_not_block_existing_capacity_and_is_cancelled_on_shutdown() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let calls = attempts.clone();
    let connector: ForwardConnector<DuplexStream> = Arc::new(move || {
        calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(std::future::pending())
    });
    let h = Harness::new(connector, 4, 0).await;
    let (_path, _peer) = h.insert_path(1, 8192);
    for session in 1..=3 {
        timeout(
            Duration::from_secs(1),
            h.transport.send_proxy_message(0, &data(key(1, session), 2)),
        )
        .await
        .unwrap()
        .unwrap();
    }
    tokio::task::yield_now().await;
    assert_eq!(
        attempts.load(Ordering::Relaxed),
        1,
        "only one expansion may be pending"
    );
    h.transport.request_shutdown();
    tokio::task::yield_now().await;
    assert!(h
        .transport
        .state
        .forward_path_create_lock
        .try_lock()
        .is_ok());
}

#[tokio::test]
async fn failed_first_connection_emits_failure_instead_of_silently_dropping_connect() {
    let mut h = Harness::new(failing_connector(Arc::new(AtomicUsize::new(0))), 2, 0).await;
    let session = key(7, 1);
    let connect = MessageType::GenericI2oConnect(generic::I2oConnect {
        tunnel_id: session.tunnel_id,
        session_id: session.session_id,
        ..Default::default()
    });
    assert!(h.transport.send_proxy_message(0, &connect).await.is_err());
    assert!(
        matches!(h.events.recv().await, Some(TransportEvent::ProxyFailed { key, .. }) if key == session)
    );
    assert!(h
        .transport
        .send_proxy_message(0, &data(session, 1))
        .await
        .is_err());
    assert!(
        h.events.try_recv().is_err(),
        "failure notification is deduplicated"
    );
}

#[tokio::test(start_paused = true)]
async fn connect_deadline_includes_waiting_for_the_creation_lock() {
    let mut h = Harness::new(Arc::new(|| Box::pin(std::future::pending())), 2, 0).await;
    let _creation = h.transport.state.forward_path_create_lock.lock().await;
    let start = tokio::time::Instant::now();
    assert!(h
        .transport
        .send_proxy_message(0, &data(key(1, 1), 1))
        .await
        .is_err());
    assert_eq!(start.elapsed(), CONNECT_TIMEOUT);
    assert!(matches!(
        h.events.recv().await,
        Some(TransportEvent::ProxyFailed { .. })
    ));
}

#[tokio::test]
async fn write_error_closes_every_bound_session_and_does_not_replay_bytes() {
    let mut h = Harness::new(failing_connector(Arc::new(AtomicUsize::new(0))), 2, 0).await;
    let (path, peer) = h.insert_path(1, 8192);
    h.transport.state.bind_session_path(key(1, 1), path.clone());
    h.transport.state.bind_session_path(key(2, 1), path.clone());
    drop(peer);
    assert!(h
        .transport
        .send_proxy_message(0, &data(key(1, 1), 20))
        .await
        .is_err());
    let mut failed = HashSet::new();
    while let Ok(event) = h.events.try_recv() {
        if let TransportEvent::ProxyFailed { key, .. } = event {
            failed.insert(key);
        }
    }
    assert_eq!(failed, HashSet::from([key(1, 1), key(2, 1)]));
    assert!(h.transport.state.forward_paths.is_empty());
    assert_eq!(path.active_sessions.load(Ordering::Relaxed), 0);
    assert_eq!(path.inflight_bytes.load(Ordering::Relaxed), 0);
    assert!(h
        .transport
        .send_proxy_message(0, &data(key(2, 1), 1))
        .await
        .is_err());
}

#[tokio::test]
async fn cancelled_partial_write_invalidates_path_and_restores_inflight_accounting() {
    let mut h = Harness::new(failing_connector(Arc::new(AtomicUsize::new(0))), 1, 0).await;
    let (path, mut peer) = h.insert_path(1, 16);
    let transport = h.transport.clone();
    let sending = tokio::spawn(async move {
        transport
            .send_proxy_message(0, &data(key(1, 1), 1024))
            .await
    });
    tokio::task::yield_now().await;
    assert!(path.inflight_bytes.load(Ordering::Relaxed) > 0);
    let next_transport = h.transport.clone();
    let queued = tokio::spawn(async move {
        next_transport
            .send_proxy_message(0, &data(key(1, 2), 3))
            .await
    });
    tokio::task::yield_now().await;
    sending.abort();
    assert!(sending.await.unwrap_err().is_cancelled());
    assert!(queued.await.unwrap().is_err());
    assert_eq!(path.inflight_bytes.load(Ordering::Relaxed), 0);
    assert!(path.closed.load(Ordering::Acquire));
    assert!(matches!(
        h.events.recv().await,
        Some(TransportEvent::Closed {
            path_id: Some(1),
            ..
        })
    ));
    h.transport.remove_path(Some(1)).await;
    let mut failed = HashSet::new();
    while let Ok(event) = h.events.try_recv() {
        if let TransportEvent::ProxyFailed { key, .. } = event {
            failed.insert(key);
        }
    }
    assert_eq!(failed, HashSet::from([key(1, 1), key(1, 2)]));
    let mut received = Vec::new();
    peer.read_to_end(&mut received).await.unwrap();
    assert_eq!(
        received.len(),
        16,
        "the queued frame must never follow the partial frame"
    );
}

#[tokio::test]
async fn composite_keys_and_path_migration_preserve_session_counts() {
    let h = Harness::new(failing_connector(Arc::new(AtomicUsize::new(0))), 2, 0).await;
    let (a, _peer_a) = h.insert_path(1, 8192);
    let (b, _peer_b) = h.insert_path(2, 8192);
    h.transport.state.bind_session_path(key(1, 1), a.clone());
    h.transport.state.bind_session_path(key(2, 1), a.clone());
    h.transport.state.bind_session_path(key(1, 1), b.clone());
    assert_eq!(a.active_sessions.load(Ordering::Relaxed), 1);
    assert_eq!(b.active_sessions.load(Ordering::Relaxed), 1);
    h.transport.state.unbind_session_path(key(1, 1));
    assert_eq!(b.active_sessions.load(Ordering::Relaxed), 0);
    assert!(h
        .transport
        .state
        .session_paths
        .lock()
        .unwrap()
        .contains_key(&key(2, 1)));
}

#[tokio::test]
async fn receipt_updates_path_clock_before_events_are_consumed() {
    let (stream, mut peer) = duplex(8192);
    let stream = Arc::new(StdMutex::new(Some(stream)));
    let connector: ForwardConnector<DuplexStream> = Arc::new(move || {
        let stream = stream.lock().unwrap().take();
        Box::pin(async move { stream.ok_or_else(|| anyhow::anyhow!("already connected")) })
    });
    let mut h = Harness::new(connector, 1, 1).await;
    h.transport.warm_up().await;
    let path = h.transport.state.forward_paths.get(&1).unwrap().clone();
    path.last_recv_secs.store(0, Ordering::Relaxed);
    // 完整的空 protobuf Pong 帧；不消费 h.events，模拟会话处理积压。
    let id =
        np_proto::message_map::get_message_id(&MessageType::GenericPong(generic::Pong::default()))
            .unwrap();
    let mut frame = vec![33];
    frame.extend_from_slice(&8u32.to_be_bytes());
    frame.extend_from_slice(&2i32.to_be_bytes());
    frame.extend_from_slice(&id.to_be_bytes());
    peer.write_all(&frame).await.unwrap();
    tokio::task::yield_now().await;
    assert!(path.last_recv_secs.load(Ordering::Relaxed) > 0);
    h.transport.state.ping_idle_forward_paths().await;
    assert_eq!(h.transport.state.forward_paths.len(), 1);
    assert!(matches!(h.events.try_recv(), Ok(TransportEvent::Frame(_))));
}

#[tokio::test(start_paused = true)]
async fn shutdown_interrupts_cleanup_waiting_for_a_busy_writer() {
    let mut h = Harness::new(failing_connector(Arc::new(AtomicUsize::new(0))), 1, 0).await;
    let (path, _peer) = h.insert_path(1, 8192);
    path.last_recv_secs
        .store(now_secs() - 15, Ordering::Relaxed);
    let _writer = path.writer.lock().await;
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;
    h.transport.request_shutdown();
    timeout(Duration::from_secs(1), &mut h.cleanup)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn cleanup_replenishes_confirmed_minimum_and_accepts_legacy_zero() {
    let peers = Arc::new(StdMutex::new(Vec::new()));
    let keep = peers.clone();
    let connector: ForwardConnector<DuplexStream> = Arc::new(move || {
        let (stream, peer) = duplex(8192);
        keep.lock().unwrap().push(peer);
        Box::pin(async move { Ok(stream) })
    });
    let h = Harness::new(connector, 2, 2).await;
    h.transport.warm_up().await;
    h.transport.remove_path(Some(1)).await;
    assert_eq!(h.transport.state.forward_paths.len(), 1);
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;
    assert_eq!(h.transport.state.forward_paths.len(), 2);
    h.transport
        .configure_from_login("legacy".into(), 2, 0, 60, false)
        .await;
    assert_eq!(h.transport.min_connections(), 0);
}
