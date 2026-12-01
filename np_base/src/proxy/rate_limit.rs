use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 允许的突发量，按当前速率折算成时间：空闲后最多可以一次放行这么久的数据量。
const BURST: Duration = Duration::from_millis(100);

/// 隧道带宽限速器（单方向），同一隧道的所有会话共享。
///
/// 采用 GCRA：记录理论到达时间 `tat`，每次预约 n 字节把它推后 n / rate，
/// 超出突发容差的部分就是调用方需要等待的时间。速率为 0 表示不限速。
pub struct RateLimiter {
    bytes_per_sec: AtomicU64,
    tat: Mutex<Instant>,
}

impl RateLimiter {
    pub fn new(bytes_per_sec: u64) -> Arc<Self> {
        Arc::new(Self {
            bytes_per_sec: AtomicU64::new(bytes_per_sec),
            tat: Mutex::new(Instant::now()),
        })
    }

    pub fn unlimited() -> Arc<Self> {
        Self::new(0)
    }

    pub fn bytes_per_sec(&self) -> u64 {
        self.bytes_per_sec.load(Ordering::Relaxed)
    }

    /// 修改速率，对正在进行的会话立即生效。速率变化时丢弃旧速率下累积的欠账。
    pub fn set_bytes_per_sec(&self, bytes_per_sec: u64) {
        if self.bytes_per_sec.swap(bytes_per_sec, Ordering::Relaxed) != bytes_per_sec {
            let now = Instant::now();
            let mut tat = self.tat.lock().unwrap_or_else(|e| e.into_inner());
            if *tat > now {
                *tat = now;
            }
        }
    }

    /// 预约 `len` 字节，返回发送前需要等待的时长。
    pub fn reserve(&self, len: usize) -> Duration {
        self.reserve_at(len, Instant::now())
    }

    fn reserve_at(&self, len: usize, now: Instant) -> Duration {
        let rate = self.bytes_per_sec();
        if rate == 0 || len == 0 {
            return Duration::ZERO;
        }
        let cost = Duration::from_secs_f64(len as f64 / rate as f64);
        let mut tat = self.tat.lock().unwrap_or_else(|e| e.into_inner());
        let next = (*tat).max(now) + cost;
        *tat = next;
        next.saturating_duration_since(now).saturating_sub(BURST)
    }
}

/// 一条隧道两个方向的限速器。
#[derive(Clone)]
pub struct TunnelRateLimiters {
    /// 入口读到、发往出口的数据（上行）。
    pub inlet: Arc<RateLimiter>,
    /// 出口读到、发回入口的数据（下行）。
    pub outlet: Arc<RateLimiter>,
}

impl TunnelRateLimiters {
    pub fn new(bytes_per_sec: u64) -> Self {
        Self {
            inlet: RateLimiter::new(bytes_per_sec),
            outlet: RateLimiter::new(bytes_per_sec),
        }
    }

    pub fn set_bytes_per_sec(&self, bytes_per_sec: u64) {
        self.inlet.set_bytes_per_sec(bytes_per_sec);
        self.outlet.set_bytes_per_sec(bytes_per_sec);
    }
}

/// 管理端配置的单位是 KiB/s，0 表示不限速。
pub fn kib_to_bytes_per_sec(kib_per_sec: u32) -> u64 {
    u64::from(kib_per_sec) * 1024
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlimited_never_waits() {
        let limiter = RateLimiter::unlimited();
        assert_eq!(limiter.reserve(usize::MAX / 2), Duration::ZERO);
    }

    #[test]
    fn burst_passes_then_waits_at_configured_rate() {
        let limiter = RateLimiter::new(1000);
        let now = Instant::now();
        // 100 字节 = 100ms，正好在突发容差内。
        assert_eq!(limiter.reserve_at(100, now), Duration::ZERO);
        // 再来 500 字节：累计 600ms，减去 100ms 容差。
        assert_eq!(limiter.reserve_at(500, now), Duration::from_millis(500));
        // 时间过去后欠账减少。
        let later = now + Duration::from_millis(500);
        assert_eq!(limiter.reserve_at(100, later), Duration::from_millis(100));
    }

    #[test]
    fn idle_time_does_not_accumulate_beyond_burst() {
        let limiter = RateLimiter::new(1000);
        let now = Instant::now();
        let later = now + Duration::from_secs(60);
        assert_eq!(limiter.reserve_at(100, later), Duration::ZERO);
        assert_eq!(limiter.reserve_at(100, later), Duration::from_millis(100));
    }

    #[test]
    fn rate_change_drops_debt_and_unlimited_stops_waiting() {
        let limiter = RateLimiter::new(1000);
        let now = Instant::now();
        assert!(limiter.reserve_at(10_000, now) > Duration::from_secs(9));
        limiter.set_bytes_per_sec(1_000_000);
        assert!(limiter.reserve(1000) < Duration::from_millis(10));
        limiter.set_bytes_per_sec(0);
        assert_eq!(limiter.reserve(1 << 30), Duration::ZERO);
    }

    #[test]
    fn kib_conversion() {
        assert_eq!(kib_to_bytes_per_sec(0), 0);
        assert_eq!(kib_to_bytes_per_sec(2), 2048);
        assert_eq!(kib_to_bytes_per_sec(u32::MAX), u64::from(u32::MAX) * 1024);
    }
}
