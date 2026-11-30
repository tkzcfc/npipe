use crate::net::session_delegate::SessionDelegate;
use crate::net::WriterMessage;
use anyhow::anyhow;
use bytes::BytesMut;
use log::{error, info};
use std::future::{poll_fn, Future};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::Poll;
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter, ReadHalf, WriteHalf,
};
use tokio::select;
use tokio::sync::broadcast;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::time::sleep;

static SESSION_COUNTER: AtomicU32 = AtomicU32::new(0);
pub fn create_session_id() -> u32 {
    loop {
        let id = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
        if id > 0 {
            return id;
        }
    }
}

/// run
///
/// [`session_id`] 会话id
///
/// [`addr`] 地址
///
/// [`delegate`] 会话代理
///
/// [`shutdown_receiver`] 监听退出消息
///
/// [`stream`]
pub async fn run<S>(
    session_id: u32,
    addr: SocketAddr,
    mut delegate: Box<dyn SessionDelegate>,
    mut shutdown_receiver: broadcast::Receiver<()>,
    stream: S,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    let (delegate_sender, delegate_receiver) = unbounded_channel::<WriterMessage>();

    if let Err(err) = delegate
        .on_session_start(session_id, &addr, delegate_sender)
        .await
    {
        error!("[{addr}] on_session_start error:{err}");
        if let Err(close_err) = delegate.on_session_close().await {
            error!("[{addr}] on_session_close after start error:{close_err}");
        }
        return;
    }

    select! {
        err = poll_read(addr, &mut delegate, reader) => {
            if let Err(err) = err {
                info!("poll read error: {}", err);
            }
        }
        _ = poll_write(addr, delegate_receiver, writer) => {}
        _ = shutdown_receiver.recv() => {}
    }

    if let Err(err) = delegate.on_session_close().await {
        error!("[{addr}] on_session_close error:{err}");
    }
}

/// 循环写入数据
///
/// 使用 `BufWriter` 批量写入减少 syscall；`Bytes` 参数直接写入无需拷贝。
async fn poll_write<S>(
    addr: SocketAddr,
    mut delegate_receiver: UnboundedReceiver<WriterMessage>,
    writer: WriteHalf<S>,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    // 64KB 写缓冲：减少 syscall 次数
    // 默认 8KB 对代理流量太小，实测 64KB 可将 syscall 次数降低约 8x
    let mut writer = BufWriter::with_capacity(65536, writer);

    while let Some(message) = delegate_receiver.recv().await {
        match message {
            WriterMessage::Close => break,
            WriterMessage::CloseDelayed(duration) => {
                sleep(duration).await;
                break;
            }
            WriterMessage::Send(data, flush) => {
                if !data.is_empty() {
                    if let Err(error) = writer.write_all(&data).await {
                        error!("[{addr}] error when write_all {}", error);
                        break;
                    }

                    if flush {
                        if let Err(error) = writer.flush().await {
                            // flush 失败说明 socket 已损坏，后续写入也会失败，直接退出
                            error!("[{addr}] error when flushing {}", error);
                            break;
                        }
                    }
                }
            }
            WriterMessage::SendTo(..) => {
                error!("[{addr}] SendTo is not supported for TCP sessions");
                break;
            }
            WriterMessage::SendToAndThen(..) => {
                error!("[{addr}] SendToAndThen is not supported for TCP sessions");
                break;
            }
            WriterMessage::SendAndThen(data, callback) => {
                if !data.is_empty() {
                    if let Err(error) = writer.write_all(&data).await {
                        error!("[{addr}] error when write_all {}", error);
                        break;
                    }
                    // flush 和 callback 并发，不互相等待
                    callback().await; // 先发 release，不等 flush
                    if let Err(error) = writer.flush().await {
                        error!("[{addr}] error when flushing {}", error);
                        break;
                    }
                } else {
                    callback().await;
                }
            }
            WriterMessage::Flush => {
                if let Err(error) = writer.flush().await {
                    error!("[{addr}] error when flushing {}", error);
                    break;
                }
            }
        }
    }

    delegate_receiver.close();
}

/// 将已读缓冲交给 delegate 循环解包。
async fn drain_frames(
    addr: SocketAddr,
    delegate: &mut Box<dyn SessionDelegate>,
    buffer: &mut BytesMut,
) -> anyhow::Result<()> {
    loop {
        if buffer.is_empty() {
            break;
        }
        let result = delegate.on_try_extract_frame(buffer).await?;
        if let Some(frame) = result {
            delegate.on_recv_frame(frame).await?;
        } else {
            break;
        }

        // Detect delegates that forget to consume buffer data.
        if buffer.len() > 10 * 1024 * 1024 {
            return Err(anyhow!(
                "[{addr}] buffer.len() is abnormal – on_try_extract_frame must consume data"
            ));
        }
    }
    Ok(())
}

enum ReadOnce {
    Bytes,
    Eof,
    Timeout,
}

async fn sleep_until_std(deadline: std::time::Instant) {
    let now = std::time::Instant::now();
    if deadline <= now {
        return;
    }
    let delay = sleep(deadline.saturating_duration_since(now));
    tokio::pin!(delay);
    poll_fn(|cx| {
        // A stalled worker can resume before Tokio's timer driver runs.
        // Recheck the absolute deadline on every poll before allowing a read.
        if deadline <= std::time::Instant::now() {
            Poll::Ready(())
        } else {
            delay.as_mut().poll(cx)
        }
    })
    .await;
}

/// 执行一次读取。若 delegate 提供截止时间，到期会唤醒而不是一直阻塞在 `read` 上。
/// 若提供 `max_additional_read`，本轮最多读那么多字节，避免一次读入突破上限。
async fn read_once<S>(
    reader: &mut ReadHalf<S>,
    delegate: &mut Box<dyn SessionDelegate>,
    buffer: &mut BytesMut,
) -> anyhow::Result<ReadOnce>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let deadline = delegate.read_deadline();
    let limit = delegate.max_additional_read(buffer.len());

    if let Some(0) = limit {
        return Ok(ReadOnce::Timeout);
    }

    if let Some(limit) = limit {
        let mut tmp = vec![0u8; limit];
        let read_res = if let Some(deadline) = deadline {
            let fut = reader.read(&mut tmp);
            tokio::pin!(fut);
            select! {
                biased;
                _ = sleep_until_std(deadline) => return Ok(ReadOnce::Timeout),
                result = &mut fut => result,
            }
        } else {
            reader.read(&mut tmp).await
        };
        let n = read_res?;
        if n == 0 {
            return Ok(ReadOnce::Eof);
        }
        buffer.extend_from_slice(&tmp[..n]);
        return Ok(ReadOnce::Bytes);
    }

    let read_res = if let Some(deadline) = deadline {
        let fut = reader.read_buf(buffer);
        tokio::pin!(fut);
        select! {
            biased;
            _ = sleep_until_std(deadline) => return Ok(ReadOnce::Timeout),
            result = &mut fut => result,
        }
    } else {
        reader.read_buf(buffer).await
    };
    let n = read_res?;
    if n == 0 {
        Ok(ReadOnce::Eof)
    } else {
        Ok(ReadOnce::Bytes)
    }
}

/// 循环读取数据
async fn poll_read<S>(
    addr: SocketAddr,
    delegate: &mut Box<dyn SessionDelegate>,
    mut reader: ReadHalf<S>,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    // 初始容量 8KB，减少初期 realloc 次数
    let mut buffer = BytesMut::with_capacity(8192);

    loop {
        // 背压检查：使用指数退避避免 CPU 空转
        if !delegate.is_ready_for_read().await {
            let mut backoff_ms = 1u64;
            loop {
                let deadline = delegate.read_deadline();
                if let Some(deadline) = deadline {
                    if deadline <= std::time::Instant::now() {
                        delegate.on_read_timeout(&mut buffer).await?;
                        drain_frames(addr, delegate, &mut buffer).await?;
                        if delegate.read_deadline().is_some() {
                            return Err(anyhow!("[{addr}] read deadline reached"));
                        }
                        backoff_ms = 1;
                        if delegate.is_ready_for_read().await {
                            break;
                        }
                        continue;
                    }
                }

                let backoff = tokio::time::Duration::from_millis(backoff_ms);
                let wait = deadline
                    .map(|deadline| {
                        backoff.min(deadline.saturating_duration_since(std::time::Instant::now()))
                    })
                    .unwrap_or(backoff);
                tokio::time::sleep(wait).await;

                // Check the absolute deadline before readiness so a newly-ready
                // delegate cannot bypass an expired read deadline.
                if delegate
                    .read_deadline()
                    .is_some_and(|deadline| deadline <= std::time::Instant::now())
                {
                    continue;
                }
                if delegate.is_ready_for_read().await {
                    break;
                }
                backoff_ms = (backoff_ms * 2).min(32); // 最大 32ms
            }
        }

        // 嗅探上限：不再读取，立即按“超限”收口，避免为判定无限累积。
        if let Some(0) = delegate.max_additional_read(buffer.len()) {
            delegate.on_read_limit(&mut buffer).await?;
            drain_frames(addr, delegate, &mut buffer).await?;
            if delegate.max_additional_read(buffer.len()) == Some(0) {
                return Err(anyhow!(
                    "[{addr}] read limit reached but buffer was not consumed"
                ));
            }
            continue;
        }

        let outcome = read_once(&mut reader, delegate, &mut buffer).await?;
        match outcome {
            ReadOnce::Eof => {
                if !buffer.is_empty() {
                    delegate.on_read_eof(&mut buffer).await?;
                    drain_frames(addr, delegate, &mut buffer).await?;
                }
                return Err(anyhow!("[{addr}] socket closed."));
            }
            ReadOnce::Timeout => {
                delegate.on_read_timeout(&mut buffer).await?;
                drain_frames(addr, delegate, &mut buffer).await?;
                if delegate.read_deadline().is_some() {
                    return Err(anyhow!("[{addr}] read deadline reached"));
                }
            }
            ReadOnce::Bytes => {
                drain_frames(addr, delegate, &mut buffer).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::session_delegate::SessionDelegate;
    use async_trait::async_trait;
    use bytes::Bytes;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::io::{duplex, AsyncWriteExt};

    struct TestDelegate {
        frames: Arc<Mutex<Vec<Vec<u8>>>>,
        events: Arc<Mutex<Vec<String>>>,
        deadline: Option<Instant>,
        cap: Option<usize>,
        /// If true, timeout/limit/eof consume the buffer (simulate forwarding).
        consume_on_interrupt: bool,
        /// If true, extract waits (returns None) for non-empty buffer like NeedMore.
        wait_extract: bool,
        consume_all_on_extract: bool,
        ready_for_read: bool,
    }

    #[async_trait]
    impl SessionDelegate for TestDelegate {
        async fn on_session_start(
            &mut self,
            _session_id: u32,
            _addr: &SocketAddr,
            _tx: tokio::sync::mpsc::UnboundedSender<WriterMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn on_session_close(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn read_deadline(&self) -> Option<Instant> {
            self.deadline
        }

        fn max_additional_read(&self, buffer_len: usize) -> Option<usize> {
            self.cap.map(|cap| cap.saturating_sub(buffer_len))
        }

        async fn on_try_extract_frame(
            &mut self,
            buffer: &mut BytesMut,
        ) -> anyhow::Result<Option<Bytes>> {
            if self.wait_extract {
                return Ok(None);
            }
            if self.consume_all_on_extract {
                let frame = buffer.split().freeze();
                return Ok(Some(frame));
            }
            Ok(Some(buffer.split().freeze()))
        }

        async fn on_recv_frame(&mut self, frame: Bytes) -> anyhow::Result<()> {
            self.frames.lock().unwrap().push(frame.to_vec());
            Ok(())
        }

        async fn is_ready_for_read(&self) -> bool {
            self.ready_for_read
        }

        async fn on_read_timeout(&mut self, buffer: &mut BytesMut) -> anyhow::Result<()> {
            self.events
                .lock()
                .unwrap()
                .push(format!("timeout:{}", buffer.len()));
            if self.consume_on_interrupt {
                self.frames.lock().unwrap().push(buffer.split().to_vec());
                self.deadline = None;
                self.cap = None;
                self.wait_extract = false;
                self.ready_for_read = true;
                return Ok(());
            }
            anyhow::bail!("timeout with no fallback")
        }

        async fn on_read_limit(&mut self, buffer: &mut BytesMut) -> anyhow::Result<()> {
            self.events
                .lock()
                .unwrap()
                .push(format!("limit:{}", buffer.len()));
            if self.consume_on_interrupt {
                self.frames.lock().unwrap().push(buffer.split().to_vec());
                self.deadline = None;
                self.cap = None;
                self.wait_extract = false;
            }
            Ok(())
        }

        async fn on_read_eof(&mut self, buffer: &mut BytesMut) -> anyhow::Result<()> {
            self.events
                .lock()
                .unwrap()
                .push(format!("eof:{}", buffer.len()));
            if self.consume_on_interrupt {
                self.frames.lock().unwrap().push(buffer.split().to_vec());
                self.deadline = None;
                self.cap = None;
                self.wait_extract = false;
            }
            Ok(())
        }
    }

    fn addr() -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], 1))
    }

    #[tokio::test]
    async fn read_once_expired_deadline_precedes_ready_data() {
        for cap in [None, Some(1024)] {
            let (mut client, server) = duplex(64);
            let (mut reader, _writer) = tokio::io::split(server);
            client.write_all(b"LLO").await.unwrap();
            let mut buffer = BytesMut::from(&b"HE"[..]);
            let mut delegate: Box<dyn SessionDelegate> = Box::new(TestDelegate {
                frames: Arc::new(Mutex::new(Vec::new())),
                events: Arc::new(Mutex::new(Vec::new())),
                deadline: Some(Instant::now()),
                cap,
                consume_on_interrupt: false,
                wait_extract: true,
                consume_all_on_extract: true,
                ready_for_read: true,
            });

            let outcome = read_once(&mut reader, &mut delegate, &mut buffer)
                .await
                .unwrap();
            assert!(matches!(outcome, ReadOnce::Timeout), "cap={cap:?}");
            assert_eq!(&buffer[..], b"HE");
            let mut unread = [0; 3];
            reader.read_exact(&mut unread).await.unwrap();
            assert_eq!(&unread, b"LLO");
        }
    }

    #[tokio::test]
    async fn read_once_deadline_precedes_data_after_reader_was_pending() {
        for cap in [None, Some(1024)] {
            let (mut client, server) = duplex(64);
            let (mut reader, _writer) = tokio::io::split(server);
            let deadline = Instant::now() + Duration::from_millis(100);
            let mut buffer = BytesMut::from(&b"HE"[..]);
            let mut delegate: Box<dyn SessionDelegate> = Box::new(TestDelegate {
                frames: Arc::new(Mutex::new(Vec::new())),
                events: Arc::new(Mutex::new(Vec::new())),
                deadline: Some(deadline),
                cap,
                consume_on_interrupt: false,
                wait_extract: true,
                consume_all_on_extract: true,
                ready_for_read: true,
            });

            let mut pending = Box::pin(read_once(&mut reader, &mut delegate, &mut buffer));
            assert!(futures::poll!(&mut pending).is_pending());
            // Simulate a stalled worker: do not yield to Tokio's timer driver before
            // making the reader ready after the absolute deadline has passed.
            std::thread::sleep(
                deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(1),
            );
            client.write_all(b"LLO").await.unwrap();

            let outcome = pending.await.unwrap();
            assert!(matches!(outcome, ReadOnce::Timeout), "cap={cap:?}");
            assert_eq!(&buffer[..], b"HE");
            let mut unread = [0; 3];
            reader.read_exact(&mut unread).await.unwrap();
            assert_eq!(&unread, b"LLO");
        }
    }

    #[tokio::test]
    async fn poll_read_timeout_wakes_without_more_data() {
        let (client, server) = duplex(64);
        let (reader, _writer) = tokio::io::split(server);
        let events = Arc::new(Mutex::new(Vec::new()));
        let frames = Arc::new(Mutex::new(Vec::new()));
        let mut delegate: Box<dyn SessionDelegate> = Box::new(TestDelegate {
            frames: frames.clone(),
            events: events.clone(),
            deadline: Some(Instant::now() + Duration::from_millis(200)),
            cap: None,
            consume_on_interrupt: false,
            wait_extract: true,
            consume_all_on_extract: true,
            ready_for_read: true,
        });
        let start = Instant::now();
        let err = poll_read(addr(), &mut delegate, reader).await.unwrap_err();
        let elapsed = start.elapsed();
        drop(client);
        assert!(
            elapsed >= Duration::from_millis(150) && elapsed < Duration::from_millis(2000),
            "elapsed={elapsed:?} err={err}"
        );
        assert!(err.to_string().contains("no fallback"), "{err}");
        let ev = events.lock().unwrap().clone();
        assert!(ev.iter().any(|e| e.starts_with("timeout:")), "{ev:?}");
    }

    #[tokio::test]
    async fn poll_read_eof_with_pending_buffer_notifies_delegate() {
        let (mut client, server) = duplex(64);
        let (reader, _writer) = tokio::io::split(server);
        let events = Arc::new(Mutex::new(Vec::new()));
        let frames = Arc::new(Mutex::new(Vec::new()));
        // First write 1 byte; extract waits (NeedMore). Then client half-closes.
        tokio::spawn(async move {
            client.write_all(&[0x00]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = client.shutdown().await;
        });
        let mut delegate: Box<dyn SessionDelegate> = Box::new(TestDelegate {
            frames: frames.clone(),
            events: events.clone(),
            deadline: Some(Instant::now() + Duration::from_secs(5)),
            cap: Some(1024),
            consume_on_interrupt: true,
            wait_extract: true,
            consume_all_on_extract: true,
            ready_for_read: true,
        });
        let err = poll_read(addr(), &mut delegate, reader).await.unwrap_err();
        assert!(err.to_string().contains("socket closed"), "{err}");
        let ev = events.lock().unwrap().clone();
        let fr = frames.lock().unwrap().clone();
        assert!(ev.iter().any(|e| e == "eof:1"), "{ev:?}");
        assert_eq!(fr, vec![vec![0x00]]);
    }

    #[tokio::test]
    async fn poll_read_cap_limits_additional_read() {
        let (mut client, server) = duplex(4096);
        let (reader, _writer) = tokio::io::split(server);
        let events = Arc::new(Mutex::new(Vec::new()));
        let frames = Arc::new(Mutex::new(Vec::new()));
        let mut delegate: Box<dyn SessionDelegate> = Box::new(TestDelegate {
            frames: frames.clone(),
            events: events.clone(),
            deadline: Some(Instant::now() + Duration::from_secs(5)),
            cap: Some(8),
            consume_on_interrupt: true,
            wait_extract: true,
            consume_all_on_extract: true,
            ready_for_read: true,
        });
        client.write_all(&[0u8; 64]).await.unwrap();
        let _ = client.shutdown().await;
        let _ = poll_read(addr(), &mut delegate, reader).await;
        let ev = events.lock().unwrap().clone();
        let fr = frames.lock().unwrap().clone();
        assert!(ev.iter().any(|e| e.starts_with("limit:")), "events={ev:?}");
        assert!(!fr.is_empty(), "limit must hand off already-read bytes");
        assert!(
            fr[0].len() <= 8,
            "sniff batch exceeded cap: first={} ev={ev:?}",
            fr[0].len()
        );
    }

    #[tokio::test]
    async fn poll_read_normal_frames_still_extracted() {
        let (mut client, server) = duplex(64);
        let (reader, _writer) = tokio::io::split(server);
        let events = Arc::new(Mutex::new(Vec::new()));
        let frames = Arc::new(Mutex::new(Vec::new()));
        tokio::spawn(async move {
            client.write_all(b"hello").await.unwrap();
            let _ = client.shutdown().await;
        });
        let mut delegate: Box<dyn SessionDelegate> = Box::new(TestDelegate {
            frames: frames.clone(),
            events: events.clone(),
            deadline: None,
            cap: None,
            consume_on_interrupt: false,
            wait_extract: false,
            consume_all_on_extract: true,
            ready_for_read: true,
        });
        let err = poll_read(addr(), &mut delegate, reader).await.unwrap_err();
        assert!(err.to_string().contains("socket closed"), "{err}");
        assert_eq!(*frames.lock().unwrap(), vec![b"hello".to_vec()]);
        assert!(events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn read_deadline_fires_while_delegate_is_not_ready() {
        let (mut client, server) = duplex(64);
        let (reader, _writer) = tokio::io::split(server);
        let events = Arc::new(Mutex::new(Vec::new()));
        let frames = Arc::new(Mutex::new(Vec::new()));
        let mut delegate: Box<dyn SessionDelegate> = Box::new(TestDelegate {
            frames: frames.clone(),
            events: events.clone(),
            deadline: Some(Instant::now() + Duration::from_millis(80)),
            cap: None,
            consume_on_interrupt: true,
            wait_extract: false,
            consume_all_on_extract: true,
            ready_for_read: false,
        });
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(140)).await;
            client.write_all(b"after-timeout").await.unwrap();
            let _ = client.shutdown().await;
        });

        let err = poll_read(addr(), &mut delegate, reader).await.unwrap_err();
        assert!(err.to_string().contains("socket closed"), "{err}");
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.starts_with("timeout:")));
        assert_eq!(
            *frames.lock().unwrap(),
            vec![Vec::new(), b"after-timeout".to_vec()]
        );
    }

    struct LifecycleDelegate {
        started:
            tokio::sync::mpsc::UnboundedSender<tokio::sync::mpsc::UnboundedSender<WriterMessage>>,
        closed: Arc<std::sync::atomic::AtomicUsize>,
        fail_start: bool,
    }

    #[async_trait]
    impl SessionDelegate for LifecycleDelegate {
        async fn on_session_start(
            &mut self,
            _session_id: u32,
            _addr: &SocketAddr,
            tx: tokio::sync::mpsc::UnboundedSender<WriterMessage>,
        ) -> anyhow::Result<()> {
            self.started.send(tx).unwrap();
            if self.fail_start {
                anyhow::bail!("partial initialization failed");
            }
            Ok(())
        }

        async fn on_session_close(&mut self) -> anyhow::Result<()> {
            self.closed.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }

        async fn on_recv_frame(&mut self, _frame: Bytes) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn lifecycle_delegate(
        fail_start: bool,
    ) -> (
        Box<dyn SessionDelegate>,
        tokio::sync::mpsc::UnboundedReceiver<tokio::sync::mpsc::UnboundedSender<WriterMessage>>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let (started_tx, started_rx) = tokio::sync::mpsc::unbounded_channel();
        let closed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (
            Box::new(LifecycleDelegate {
                started: started_tx,
                closed: closed.clone(),
                fail_start,
            }),
            started_rx,
            closed,
        )
    }

    #[tokio::test]
    async fn session_start_error_runs_close_hook_for_partial_initialization() {
        let (_client, server) = duplex(64);
        let (delegate, mut started, closed) = lifecycle_delegate(true);
        let (_shutdown, shutdown_rx) = broadcast::channel(1);
        let task = tokio::spawn(run(7, addr(), delegate, shutdown_rx, server));
        let _writer = started.recv().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(closed.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn tcp_send_to_closes_session_without_panicking() {
        let (_client, server) = duplex(64);
        let (delegate, mut started, closed) = lifecycle_delegate(false);
        let (_shutdown, shutdown_rx) = broadcast::channel(1);
        let task = tokio::spawn(run(8, addr(), delegate, shutdown_rx, server));
        let writer = started.recv().await.unwrap();
        writer
            .send(WriterMessage::SendTo(
                Bytes::from_static(b"invalid"),
                addr(),
            ))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(closed.load(Ordering::Acquire), 1);
    }
}
