//! The parts that make the mock behave like a service with limited capacity:
//! a concurrency gate with a bounded queue, a token-bucket rate limiter,
//! and latency sampling.

use crate::config::{Balancer, Capacity, Latency, LoadStep, RateLimit};
use rand_distr::{Distribution, LogNormal, Normal};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering, Ordering::SeqCst};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

// ---------- concurrency gate ----------

#[derive(Debug)]
pub enum GateError {
    QueueFull,
    QueueTimeout,
}

#[derive(Debug, Default)]
pub struct Gate {
    pub in_flight: AtomicUsize,
    pub queued: AtomicUsize,
    notify: Notify,
}

/// Holds one processing slot; frees it when dropped. It owns its gate, so it can be
/// moved into a task that outlives the request.
pub struct Permit(Arc<Gate>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, SeqCst);
        self.0.notify.notify_one();
    }
}

struct QueueSlot<'a>(&'a AtomicUsize);

impl Drop for QueueSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

impl Gate {
    /// Takes a slot if fewer than `max` are in use. Returns the new in-flight count.
    fn try_take(&self, max: usize) -> Option<usize> {
        let mut cur = self.in_flight.load(SeqCst);
        loop {
            if max != 0 && cur >= max {
                return None;
            }
            match self.in_flight.compare_exchange_weak(cur, cur + 1, SeqCst, SeqCst) {
                Ok(_) => return Some(cur + 1),
                Err(actual) => cur = actual,
            }
        }
    }

    /// Waits for a slot. Queue size and timeout come from `cap`; the slot count is read
    /// through `live_max` on every try, so a raised limit also frees requests already waiting.
    pub async fn acquire(
        self: &Arc<Self>,
        cap: &Capacity,
        live_max: impl Fn() -> usize,
    ) -> Result<(Permit, usize), GateError> {
        if let Some(n) = self.try_take(live_max()) {
            return Ok((Permit(self.clone()), n));
        }

        let position = self.queued.fetch_add(1, SeqCst);
        let _slot = QueueSlot(&self.queued);
        if position >= cap.queue_size {
            return Err(GateError::QueueFull);
        }
        let deadline = (cap.queue_timeout_ms > 0).then(|| Instant::now() + Duration::from_millis(cap.queue_timeout_ms));

        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable(); // register before checking, so no wake-up is missed
            if let Some(n) = self.try_take(live_max()) {
                return Ok((Permit(self.clone()), n));
            }
            match deadline {
                Some(d) => {
                    if tokio::time::timeout_at(d, notified).await.is_err() {
                        return Err(GateError::QueueTimeout);
                    }
                }
                None => notified.await,
            }
        }
    }

    /// Wakes all waiters, e.g. after max_concurrency was raised.
    pub fn wake_all(&self) {
        self.notify.notify_waiters();
    }
}

/// Limits of one route. Kept across config changes (matched by method and path),
/// so a PATCH does not reset the count of requests already in flight.
#[derive(Debug, Default)]
pub struct RouteState {
    pub gate: Arc<Gate>,
    pub bucket: TokenBucket,
    pub max_concurrency: AtomicUsize,
    /// Requests, chosen responses and latency of this route.
    pub stats: crate::metrics::RouteStats,
}

/// One simulated pod: its own slots and queue, and how many requests it was given.
#[derive(Debug, Default)]
pub struct PodState {
    pub gate: Arc<Gate>,
    pub requests: AtomicU64,
}

/// Picks the pod for the next request. `next` is a shared round-robin counter.
pub fn pick_pod(balancer: Balancer, pods: &[Arc<PodState>], next: &AtomicUsize) -> usize {
    let n = pods.len();
    if n <= 1 {
        return 0;
    }
    let turn = next.fetch_add(1, SeqCst);
    match balancer {
        Balancer::RoundRobin => turn % n,
        Balancer::Random => rand::random_range(0..n),
        // Fewest requests in progress or waiting; ties go round-robin so load still spreads.
        Balancer::LeastConnections => (0..n)
            .map(|k| (turn + k) % n)
            .min_by_key(|&i| pods[i].gate.in_flight.load(SeqCst) + pods[i].gate.queued.load(SeqCst))
            .unwrap_or(0),
    }
}

// ---------- rate limit ----------

/// A token bucket as GCRA: one atomic "theoretical arrival time" instead of a lock, so
/// requests on different cores do not wait for each other. Same rps and burst behaviour.
#[derive(Debug)]
pub struct TokenBucket {
    origin: std::time::Instant,
    /// When the bucket would be full again, in nanoseconds after `origin`. 0 = full now.
    tat_ns: AtomicU64,
}

impl Default for TokenBucket {
    fn default() -> Self {
        Self { origin: std::time::Instant::now(), tat_ns: AtomicU64::new(0) }
    }
}

impl TokenBucket {
    pub fn try_take(&self, rl: &RateLimit) -> bool {
        if rl.rps <= 0.0 {
            return true;
        }
        let burst = if rl.burst > 0.0 { rl.burst } else { rl.rps.max(1.0) };
        let interval = 1e9 / rl.rps; // nanoseconds one token takes to refill
        let now = self.origin.elapsed().as_nanos() as f64;
        let mut tat = self.tat_ns.load(Ordering::Acquire);
        loop {
            let next = (tat as f64).max(now) + interval;
            if next - now > burst * interval {
                return false; // fewer than one token left
            }
            match self.tat_ns.compare_exchange_weak(tat, next as u64, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(current) => tat = current,
            }
        }
    }
}

// ---------- latency ----------

pub fn sample_ms<R: rand::Rng + ?Sized>(l: &Latency, rng: &mut R) -> f64 {
    let v = match *l {
        Latency::None => 0.0,
        Latency::Fixed { ms } => ms,
        Latency::Uniform { min_ms, max_ms } => {
            if max_ms > min_ms {
                rand::RngExt::random_range(rng, min_ms..=max_ms)
            } else {
                min_ms
            }
        }
        Latency::Normal { mean_ms, stddev_ms } => {
            Normal::new(mean_ms, stddev_ms).map(|d| d.sample(rng)).unwrap_or(mean_ms)
        }
        Latency::Lognormal { median_ms, p99_ms } => {
            // p99 of a lognormal is exp(mu + 2.326 * sigma)
            let mu = median_ms.ln();
            let sigma = (p99_ms.ln() - mu) / 2.326_348;
            LogNormal::new(mu, sigma).map(|d| d.sample(rng)).unwrap_or(median_ms)
        }
    };
    v.max(0.0)
}

/// Extra latency from the highest load step whose threshold is exceeded (curve is sorted).
pub fn load_extra_ms(curve: &[LoadStep], in_flight: usize) -> f64 {
    curve.iter().rev().find(|s| in_flight > s.above_inflight).map_or(0.0, |s| s.extra_ms as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use arc_swap::ArcSwap;

    fn cfg(max: usize, queue: usize, timeout_ms: u64) -> Arc<ArcSwap<Config>> {
        let c = Config {
            capacity: Capacity {
                max_concurrency: max,
                queue_size: queue,
                queue_timeout_ms: timeout_ms,
                reject_status: 503,
            },
            ..Config::default()
        };
        Arc::new(ArcSwap::from_pointee(c))
    }

    async fn acquire(gate: &Arc<Gate>, cfg: &ArcSwap<Config>) -> Result<(Permit, usize), GateError> {
        let cap = cfg.load().capacity.clone();
        gate.acquire(&cap, || cfg.load().capacity.max_concurrency).await
    }

    async fn until(cond: impl Fn() -> bool) {
        for _ in 0..1000 {
            if cond() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("condition never became true");
    }

    #[tokio::test(start_paused = true)]
    async fn takes_free_slots_and_releases_them() {
        let (gate, cfg) = (Arc::new(Gate::default()), cfg(2, 0, 100));
        let (a, n1) = acquire(&gate, &cfg).await.unwrap();
        let (b, n2) = acquire(&gate, &cfg).await.unwrap();
        assert_eq!((n1, n2), (1, 2));
        assert_eq!(gate.in_flight.load(SeqCst), 2);
        drop((a, b));
        assert_eq!(gate.in_flight.load(SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn unlimited_when_max_is_zero() {
        let (gate, cfg) = (Arc::new(Gate::default()), cfg(0, 0, 100));
        let mut held = Vec::new();
        for _ in 0..500 {
            held.push(acquire(&gate, &cfg).await.unwrap());
        }
        assert_eq!(gate.in_flight.load(SeqCst), 500);
    }

    #[tokio::test(start_paused = true)]
    async fn rejects_when_queue_is_full_and_serves_waiter_on_release() {
        let (gate, cfg) = (Arc::new(Gate::default()), cfg(1, 1, 10_000));
        let held = acquire(&gate, &cfg).await.unwrap();
        let waiter = {
            let (gate, cfg) = (gate.clone(), cfg.clone());
            tokio::spawn(async move { acquire(&gate, &cfg).await.map(|(_, n)| n) })
        };
        until(|| gate.queued.load(SeqCst) == 1).await;
        assert!(matches!(acquire(&gate, &cfg).await, Err(GateError::QueueFull)));
        assert_eq!(gate.queued.load(SeqCst), 1, "a rejected request must leave the queue");
        drop(held);
        assert_eq!(waiter.await.unwrap().unwrap(), 1);
        assert_eq!(gate.queued.load(SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn times_out_in_the_queue() {
        let (gate, cfg) = (Arc::new(Gate::default()), cfg(1, 5, 100));
        let _held = acquire(&gate, &cfg).await.unwrap();
        let start = Instant::now();
        assert!(matches!(acquire(&gate, &cfg).await, Err(GateError::QueueTimeout)));
        assert_eq!(start.elapsed(), Duration::from_millis(100));
        assert_eq!(gate.queued.load(SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn zero_timeout_waits_until_a_slot_frees() {
        let (gate, cfg) = (Arc::new(Gate::default()), cfg(1, 5, 0));
        let held = acquire(&gate, &cfg).await.unwrap();
        let waiter = {
            let (gate, cfg) = (gate.clone(), cfg.clone());
            tokio::spawn(async move { acquire(&gate, &cfg).await.is_ok() })
        };
        until(|| gate.queued.load(SeqCst) == 1).await;
        tokio::time::advance(Duration::from_secs(3600)).await;
        assert!(!waiter.is_finished());
        drop(held);
        assert!(waiter.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn raising_capacity_wakes_waiters() {
        let (gate, cfg) = (Arc::new(Gate::default()), cfg(1, 5, 10_000));
        let _held = acquire(&gate, &cfg).await.unwrap();
        let waiter = {
            let (gate, cfg) = (gate.clone(), cfg.clone());
            tokio::spawn(async move { acquire(&gate, &cfg).await.map(|(_, n)| n) })
        };
        until(|| gate.queued.load(SeqCst) == 1).await;
        let mut bigger = (**cfg.load()).clone();
        bigger.capacity.max_concurrency = 2;
        cfg.store(Arc::new(bigger));
        gate.wake_all();
        assert_eq!(waiter.await.unwrap().unwrap(), 2);
    }

    #[test]
    fn token_bucket() {
        let off = RateLimit { rps: 0.0, burst: 0.0, status: 429 };
        let b = TokenBucket::default();
        assert!((0..1000).all(|_| b.try_take(&off)));

        let slow = RateLimit { rps: 0.001, burst: 3.0, status: 429 };
        let b = TokenBucket::default();
        assert_eq!((0..10).filter(|_| b.try_take(&slow)).count(), 3, "burst is the bucket size");

        let no_burst = RateLimit { rps: 0.001, burst: 0.0, status: 429 };
        let b = TokenBucket::default();
        assert_eq!((0..10).filter(|_| b.try_take(&no_burst)).count(), 1, "burst defaults to max(rps, 1)");
    }

    #[test]
    fn token_bucket_refills() {
        let rl = RateLimit { rps: 1000.0, burst: 1.0, status: 429 };
        let b = TokenBucket::default();
        assert!(b.try_take(&rl));
        assert!(!b.try_take(&rl));
        std::thread::sleep(Duration::from_millis(5));
        assert!(b.try_take(&rl));
    }

    #[test]
    fn token_bucket_under_contention_admits_exactly_the_burst() {
        // Almost no refill during the test, so exactly `burst` takes may succeed, however
        // the threads interleave.
        let rl = RateLimit { rps: 0.001, burst: 500.0, status: 429 };
        let b = Arc::new(TokenBucket::default());
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (b, rl) = (b.clone(), rl.clone());
                std::thread::spawn(move || (0..1000).filter(|_| b.try_take(&rl)).count())
            })
            .collect();
        let taken: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
        assert_eq!(taken, 500);
    }

    #[test]
    fn latency_distributions() {
        assert_eq!(sample_ms(&Latency::None, &mut rand::rng()), 0.0);
        assert_eq!(sample_ms(&Latency::Fixed { ms: 7.0 }, &mut rand::rng()), 7.0);
        assert_eq!(sample_ms(&Latency::Uniform { min_ms: 3.0, max_ms: 3.0 }, &mut rand::rng()), 3.0);
        for _ in 0..1000 {
            let u = sample_ms(&Latency::Uniform { min_ms: 10.0, max_ms: 20.0 }, &mut rand::rng());
            assert!((10.0..=20.0).contains(&u));
            assert!(
                sample_ms(&Latency::Normal { mean_ms: 1.0, stddev_ms: 50.0 }, &mut rand::rng()) >= 0.0,
                "never negative"
            );
        }

        let mut v: Vec<f64> = (0..20_000)
            .map(|_| sample_ms(&Latency::Lognormal { median_ms: 40.0, p99_ms: 250.0 }, &mut rand::rng()))
            .collect();
        v.sort_by(f64::total_cmp);
        let (median, p99) = (v[v.len() / 2], v[v.len() * 99 / 100]);
        assert!((34.0..46.0).contains(&median), "median {median}");
        assert!((190.0..320.0).contains(&p99), "p99 {p99}");
        assert_eq!(sample_ms(&Latency::Lognormal { median_ms: 40.0, p99_ms: 40.0 }, &mut rand::rng()), 40.0);
    }

    #[test]
    fn load_curve_uses_highest_passed_threshold() {
        let curve = [LoadStep { above_inflight: 10, extra_ms: 5 }, LoadStep { above_inflight: 20, extra_ms: 50 }];
        assert_eq!(load_extra_ms(&curve, 10), 0.0);
        assert_eq!(load_extra_ms(&curve, 11), 5.0);
        assert_eq!(load_extra_ms(&curve, 20), 5.0);
        assert_eq!(load_extra_ms(&curve, 21), 50.0);
        assert_eq!(load_extra_ms(&[], 999), 0.0);
    }
}
