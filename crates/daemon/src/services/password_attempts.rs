//! One budget per daemon password store, shared by HTTP, WS and password changes.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

const CONCURRENT: usize = 2;
const QUEUED: usize = 16;

pub(super) struct Attempts {
    capacity: Arc<Semaphore>,
    workers: Arc<Semaphore>,
    pacing: Mutex<Pacing>,
}

impl Default for Attempts {
    fn default() -> Self {
        Self {
            capacity: Arc::new(Semaphore::new(CONCURRENT + QUEUED)),
            workers: Arc::new(Semaphore::new(CONCURRENT)),
            pacing: Mutex::default(),
        }
    }
}

#[derive(Default)]
struct Pacing {
    failures: u32,
    last: Option<Instant>,
    next: Option<Instant>,
}

impl Pacing {
    fn expired(&self, now: Instant) -> bool {
        self.last
            .is_some_and(|t| now.duration_since(t) >= Duration::from_secs(60))
    }

    fn spacing(&self) -> Duration {
        match self.failures {
            0..=3 => Duration::ZERO,
            4..=7 => Duration::from_millis(500 << (self.failures - 4)),
            _ => Duration::from_secs(5),
        }
    }

    fn reserve(&mut self, now: Instant) -> Duration {
        if self.expired(now) {
            *self = Self::default();
        }
        if let Some(next) = self.next.filter(|t| *t > now) {
            self.next = Some(next + self.spacing());
            return next - now;
        }
        Duration::ZERO
    }

    fn record(&mut self, now: Instant, success: bool) {
        if success || self.expired(now) {
            *self = Self::default();
        }
        if !success {
            self.failures = self.failures.saturating_add(1);
            self.last = Some(now);
            self.next = self.next.max(Some(now + self.spacing()));
        }
    }
}

#[derive(Debug)]
pub(crate) struct Throttled;

impl Attempts {
    pub(super) fn reset(&self) {
        *self.pacing.lock().unwrap() = Pacing::default();
    }

    pub(super) async fn verify(&self, candidate: String, hash: String) -> Result<bool, Throttled> {
        let slot = self
            .capacity
            .clone()
            .try_acquire_owned()
            .map_err(|_| Throttled)?;
        let worker = self.workers.clone().acquire_owned().await.unwrap();
        let delay = self.pacing.lock().unwrap().reserve(Instant::now());
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        // Keep both permits until bcrypt finishes even if the caller disconnects.
        let (ok, _permits) = tokio::task::spawn_blocking(move || {
            (
                paseo_core::auth::bcrypt_verify(&candidate, &hash),
                (slot, worker),
            )
        })
        .await
        .expect("bcrypt worker failed");
        self.pacing.lock().unwrap().record(Instant::now(), ok);
        Ok(ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacing_resets_after_success_or_idle_window() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        for _ in 0..3 {
            pacing.record(now, false);
            assert_eq!(pacing.reserve(now), Duration::ZERO);
        }
        pacing.record(now, false);
        assert_eq!(pacing.reserve(now), Duration::from_millis(500));
        assert_eq!(pacing.reserve(now), Duration::from_secs(1));
        pacing.record(now, true);
        assert_eq!(pacing.reserve(now), Duration::ZERO);
        for _ in 0..8 {
            pacing.record(now, false);
        }
        assert_eq!(pacing.reserve(now), Duration::from_secs(5));
        assert_eq!(
            pacing.reserve(now + Duration::from_secs(60)),
            Duration::ZERO
        );
        assert_eq!(pacing.failures, 0);
    }
}
