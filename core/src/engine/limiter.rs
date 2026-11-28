//! Общее на все потоки ограничение скорости (token bucket).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

pub struct Limiter {
    /// Байт в секунду; 0 — без ограничения.
    rate: AtomicU64,
    state: Mutex<(f64, Instant)>,
}

impl Default for Limiter {
    fn default() -> Self {
        Limiter::new(0)
    }
}

impl Limiter {
    pub fn new(rate: u64) -> Self {
        Limiter { rate: AtomicU64::new(rate), state: Mutex::new((rate as f64, Instant::now())) }
    }

    pub fn set_rate(&self, rate: u64) {
        self.rate.store(rate, Ordering::Relaxed);
    }

    pub fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// Получили `n` байт — подождать, если превышаем лимит.
    pub async fn take(&self, n: u64) {
        let rate = self.rate();
        if rate == 0 {
            return;
        }
        let wait = {
            let mut st = self.state.lock().await;
            let now = Instant::now();
            let elapsed = now.duration_since(st.1).as_secs_f64();
            st.0 = (st.0 + elapsed * rate as f64).min(rate as f64);
            st.1 = now;
            st.0 -= n as f64;
            if st.0 >= 0.0 { Duration::ZERO } else { Duration::from_secs_f64(-st.0 / rate as f64) }
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn limits_rate() {
        let l = Limiter::new(1_000_000);
        let t = Instant::now();
        for _ in 0..30 {
            l.take(100_000).await;
        }
        // 3 МБ при 1 МБ/с и запасе в 1 с — не меньше ~2 с
        assert!(t.elapsed() >= Duration::from_millis(1800), "{:?}", t.elapsed());
    }

    #[tokio::test]
    async fn unlimited_is_instant() {
        let l = Limiter::new(0);
        let t = Instant::now();
        l.take(u64::MAX / 2).await;
        assert!(t.elapsed() < Duration::from_millis(50));
    }
}
