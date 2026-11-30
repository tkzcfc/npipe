use once_cell::sync::Lazy;
use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 统计失败次数的滑动窗口
const WINDOW: Duration = Duration::from_secs(5 * 60);
/// 窗口内允许的最大失败次数，达到即锁定
const MAX_FAILURES: usize = 5;
/// 锁定时长
const LOCKOUT: Duration = Duration::from_secs(15 * 60);
/// 条目数量上限，超过则清理过期项，避免被轮换 key 撑爆内存
const MAX_ENTRIES: usize = 10_000;
/// Fixed-size overflow tracking avoids turning main-map capacity into a global lockout.
const OVERFLOW_BUCKETS: usize = 256;
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60);

struct Attempts {
    failures: Vec<Instant>,
    locked_until: Option<Instant>,
}

struct LoginAttempts {
    // Keep cached keys bounded even when an unauthenticated username is very long.
    entries: HashMap<u64, Attempts>,
    // When the main map is full, overflow identities share a keyed-hash bucket.
    // This bounds memory and retains rate limiting, at the cost of localized false
    // positives between identities that collide in the same bucket.
    overflow: Vec<Attempts>,
    key_hasher: RandomState,
    last_cleanup: Instant,
}

impl Attempts {
    fn prune(&mut self, now: Instant) {
        self.failures.retain(|t| now.duration_since(*t) < WINDOW);
        if self.locked_until.is_some_and(|until| until <= now) {
            self.locked_until = None;
        }
    }

    fn is_active(&self) -> bool {
        self.locked_until.is_some() || !self.failures.is_empty()
    }
}

impl LoginAttempts {
    fn new(now: Instant) -> Self {
        Self {
            entries: HashMap::new(),
            overflow: (0..OVERFLOW_BUCKETS)
                .map(|_| Attempts {
                    failures: Vec::new(),
                    locked_until: None,
                })
                .collect(),
            key_hasher: RandomState::new(),
            last_cleanup: now,
        }
    }

    fn key_hash(&self, key: &str) -> u64 {
        let mut hasher = self.key_hasher.build_hasher();
        key.hash(&mut hasher);
        hasher.finish()
    }

    fn overflow_index(key_hash: u64) -> usize {
        key_hash as usize % OVERFLOW_BUCKETS
    }

    fn cleanup(&mut self, now: Instant) {
        if now.duration_since(self.last_cleanup) < CLEANUP_INTERVAL {
            return;
        }
        self.entries.retain(|_, attempt| {
            attempt.prune(now);
            attempt.locked_until.is_some() || !attempt.failures.is_empty()
        });
        self.last_cleanup = now;
    }

    fn locked_secs_remaining(&mut self, key: &str, now: Instant) -> Option<u64> {
        self.cleanup(now);
        let key_hash = self.key_hash(key);
        if let Some(attempt) = self.entries.get_mut(&key_hash) {
            attempt.prune(now);
            return attempt
                .locked_until
                .map(|until| (until - now).as_secs() + 1);
        }
        let attempt = &mut self.overflow[Self::overflow_index(key_hash)];
        attempt.prune(now);
        if self.entries.len() >= MAX_ENTRIES || attempt.is_active() {
            return attempt
                .locked_until
                .map(|until| (until - now).as_secs() + 1);
        }
        None
    }

    fn record_failure(&mut self, key: &str, now: Instant) {
        self.cleanup(now);
        let key_hash = self.key_hash(key);
        let attempt = if self.entries.contains_key(&key_hash) {
            self.entries.get_mut(&key_hash).unwrap()
        } else {
            let overflow_index = Self::overflow_index(key_hash);
            self.overflow[overflow_index].prune(now);
            if self.entries.len() >= MAX_ENTRIES || self.overflow[overflow_index].is_active() {
                &mut self.overflow[overflow_index]
            } else {
                self.entries.entry(key_hash).or_insert_with(|| Attempts {
                    failures: Vec::new(),
                    locked_until: None,
                })
            }
        };
        attempt.prune(now);
        if attempt.locked_until.is_some() {
            return;
        }
        attempt.failures.push(now);
        if attempt.failures.len() >= MAX_FAILURES {
            attempt.locked_until = Some(now + LOCKOUT);
            attempt.failures.clear();
        }
    }

    fn record_success(&mut self, key: &str) {
        self.entries.remove(&self.key_hash(key));
    }
}

static LOGIN_ATTEMPTS: Lazy<Mutex<LoginAttempts>> =
    Lazy::new(|| Mutex::new(LoginAttempts::new(Instant::now())));

/// 若该 key 处于锁定期，返回剩余锁定秒数
pub fn locked_secs_remaining(key: &str) -> Option<u64> {
    LOGIN_ATTEMPTS
        .lock()
        .unwrap()
        .locked_secs_remaining(key, Instant::now())
}

/// 记录一次登录失败，窗口内累计达到阈值则进入锁定
pub fn record_failure(key: &str) {
    LOGIN_ATTEMPTS
        .lock()
        .unwrap()
        .record_failure(key, Instant::now());
}

/// 登录成功，清除该 key 的失败计数
pub fn record_success(key: &str) {
    LOGIN_ATTEMPTS.lock().unwrap().record_success(key);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_failures_and_overflow_lockouts_are_reclaimed() {
        let now = Instant::now();
        let mut limiter = LoginAttempts::new(now);
        for i in 0..MAX_ENTRIES {
            limiter.record_failure(&format!("user-{i}"), now);
        }
        assert_eq!(limiter.locked_secs_remaining("new-user", now), None);

        for _ in 0..MAX_FAILURES {
            limiter.record_failure("overflow-user", now);
        }
        assert!(limiter
            .locked_secs_remaining("overflow-user", now)
            .is_some());

        let later = now + LOCKOUT + Duration::from_secs(1);
        assert_eq!(limiter.locked_secs_remaining("new-user", later), None);
        assert!(limiter.entries.is_empty());
        assert_eq!(limiter.locked_secs_remaining("overflow-user", later), None);
    }

    #[test]
    fn key_churn_cannot_exceed_capacity_or_evict_an_active_lockout() {
        let now = Instant::now();
        let mut limiter = LoginAttempts::new(now);
        for _ in 0..MAX_FAILURES {
            limiter.record_failure("admin", now);
        }
        for i in 0..MAX_ENTRIES - 1 {
            limiter.record_failure(&format!("user-{i}"), now);
        }
        // Filling the main map alone does not reject an unrelated new identity.
        assert_eq!(
            limiter.locked_secs_remaining("fresh-unrelated-key", now),
            None
        );

        for i in 0..MAX_ENTRIES + 100 {
            limiter.record_failure(&format!("churn-{i}"), now);
        }
        assert_eq!(limiter.entries.len(), MAX_ENTRIES);
        assert_eq!(limiter.overflow.len(), OVERFLOW_BUCKETS);
        assert!(limiter.locked_secs_remaining("admin", now).is_some());
        assert!(limiter
            .locked_secs_remaining("admin", now + WINDOW)
            .is_some());
        assert_eq!(limiter.locked_secs_remaining("admin", now + LOCKOUT), None);
    }

    #[test]
    fn overflow_failures_are_limited_and_success_does_not_clear_a_collision() {
        let now = Instant::now();
        let mut limiter = LoginAttempts::new(now);
        for i in 0..MAX_ENTRIES {
            limiter.record_failure(&format!("main-{i}"), now);
        }

        let mut seen = vec![None; OVERFLOW_BUCKETS];
        let (first, second) = (0..=OVERFLOW_BUCKETS)
            .find_map(|i| {
                let key = format!("overflow-collision-{i}");
                let bucket = LoginAttempts::overflow_index(limiter.key_hash(&key));
                seen[bucket]
                    .replace(key.clone())
                    .map(|previous| (previous, key))
            })
            .unwrap();

        for _ in 0..MAX_FAILURES {
            limiter.record_failure(&first, now);
        }
        assert!(limiter.locked_secs_remaining(&first, now).is_some());

        // Overflow state is shared by colliding keys, so a success cannot safely
        // clear it for just one key. Main-map keys still clear independently.
        limiter.record_success(&second);
        assert!(limiter.locked_secs_remaining(&first, now).is_some());
        assert!(limiter.locked_secs_remaining(&second, now).is_some());

        assert_eq!(limiter.entries.len(), MAX_ENTRIES);
        assert_eq!(limiter.overflow.len(), OVERFLOW_BUCKETS);
    }

    #[test]
    fn failures_outside_window_do_not_accumulate() {
        let now = Instant::now();
        let mut limiter = LoginAttempts::new(now);
        for i in 0..MAX_FAILURES {
            let time = now + WINDOW * i as u32;
            limiter.record_failure("user", time);
            assert_eq!(limiter.locked_secs_remaining("user", time), None);
        }
    }

    #[test]
    fn successful_main_key_clears_only_its_own_lockout() {
        let now = Instant::now();
        let mut limiter = LoginAttempts::new(now);
        for key in ["successful-user", "other-locked-user"] {
            for _ in 0..MAX_FAILURES {
                limiter.record_failure(key, now);
            }
        }

        limiter.record_success("successful-user");
        assert_eq!(limiter.locked_secs_remaining("successful-user", now), None);
        assert!(limiter
            .locked_secs_remaining("other-locked-user", now)
            .is_some());
    }

    #[test]
    fn long_keys_remain_bounded_in_overflow_buckets() {
        let now = Instant::now();
        let mut limiter = LoginAttempts::new(now);
        for i in 0..MAX_ENTRIES {
            limiter.record_failure(&format!("main-{i}"), now);
        }
        let key = "x".repeat(256 * 1024);
        for _ in 0..MAX_FAILURES {
            limiter.record_failure(&key, now);
        }
        assert_eq!(limiter.entries.len(), MAX_ENTRIES);
        assert_eq!(limiter.overflow.len(), OVERFLOW_BUCKETS);
        assert!(limiter.locked_secs_remaining(&key, now).is_some());
        limiter.record_success(&key);
        // Success cannot remove shared overflow history; it remains rate-limited.
        assert!(limiter.locked_secs_remaining(&key, now).is_some());
    }
}
