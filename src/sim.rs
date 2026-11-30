//! The parts that make the mock behave like a service with limited capacity:
//! a concurrency gate with a bounded queue, a token-bucket rate limiter,
//! latency sampling, and Prometheus metrics.

use crate::config::{Capacity, Config, Latency, LoadStep, RateLimit};
use rand_distr::{Distribution, LogNormal, Normal};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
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

/// Holds one processing slot; frees it when dropped (also when the client disconnects).
pub struct Permit<'a>(&'a Gate);

impl Drop for Permit<'_> {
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
        &self,
        cap: &Capacity,
        live_max: impl Fn() -> usize,
    ) -> Result<(Permit<'_>, usize), GateError> {
        if let Some(n) = self.try_take(live_max()) {
            return Ok((Permit(self), n));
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
                return Ok((Permit(self), n));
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
    pub gate: Gate,
    pub bucket: TokenBucket,
    pub max_concurrency: AtomicUsize,
}

// ---------- rate limit ----------

#[derive(Debug)]
pub struct TokenBucket(Mutex<(f64, std::time::Instant)>);

impl Default for TokenBucket {
    fn default() -> Self {
        Self(Mutex::new((f64::INFINITY, std::time::Instant::now())))
    }
}

impl TokenBucket {
    pub fn try_take(&self, rl: &RateLimit) -> bool {
        if rl.rps <= 0.0 {
            return true;
        }
        let burst = if rl.burst > 0.0 { rl.burst } else { rl.rps.max(1.0) };
        let mut g = self.0.lock().unwrap();
        let now = std::time::Instant::now();
        let refill = now.duration_since(g.1).as_secs_f64() * rl.rps;
        g.0 = (g.0 + refill).min(burst);
        g.1 = now;
        if g.0 >= 1.0 {
            g.0 -= 1.0;
            true
        } else {
            false
        }
    }
}

// ---------- latency ----------

pub fn sample_ms(l: &Latency) -> f64 {
    let mut rng = rand::rng();
    let v = match *l {
        Latency::None => 0.0,
        Latency::Fixed { ms } => ms,
        Latency::Uniform { min_ms, max_ms } => {
            if max_ms > min_ms {
                rand::RngExt::random_range(&mut rng, min_ms..=max_ms)
            } else {
                min_ms
            }
        }
        Latency::Normal { mean_ms, stddev_ms } => {
            Normal::new(mean_ms, stddev_ms).map(|d| d.sample(&mut rng)).unwrap_or(mean_ms)
        }
        Latency::Lognormal { median_ms, p99_ms } => {
            // p99 of a lognormal is exp(mu + 2.326 * sigma)
            let mu = median_ms.ln();
            let sigma = (p99_ms.ln() - mu) / 2.326_348;
            LogNormal::new(mu, sigma).map(|d| d.sample(&mut rng)).unwrap_or(median_ms)
        }
    };
    v.max(0.0)
}

/// Extra latency from the highest load step whose threshold is exceeded (curve is sorted).
pub fn load_extra_ms(curve: &[LoadStep], in_flight: usize) -> f64 {
    curve.iter().rev().find(|s| in_flight > s.above_inflight).map_or(0.0, |s| s.extra_ms as f64)
}

// ---------- metrics ----------

/// Name, help text and how to read the value from a route.
type RouteGauge = (&'static str, &'static str, fn(&crate::config::Route) -> f64);

const BUCKETS_S: [f64; 15] = [0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0];

#[derive(Default)]
pub struct Histogram {
    buckets: [AtomicU64; 16], // last one is +Inf
    sum_us: AtomicU64,
}

impl Histogram {
    pub fn observe(&self, d: Duration) {
        let s = d.as_secs_f64();
        let i = BUCKETS_S.iter().position(|b| s <= *b).unwrap_or(BUCKETS_S.len());
        self.buckets[i].fetch_add(1, SeqCst);
        self.sum_us.fetch_add(d.as_micros() as u64, SeqCst);
    }

    fn render(&self, name: &str, help: &str, out: &mut String) {
        use std::fmt::Write;
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} histogram");
        let mut cum = 0;
        for (i, b) in BUCKETS_S.iter().enumerate() {
            cum += self.buckets[i].load(SeqCst);
            let _ = writeln!(out, "{name}_bucket{{le=\"{b}\"}} {cum}");
        }
        cum += self.buckets[BUCKETS_S.len()].load(SeqCst);
        let _ = writeln!(out, "{name}_bucket{{le=\"+Inf\"}} {cum}");
        let _ = writeln!(out, "{name}_sum {}", self.sum_us.load(SeqCst) as f64 / 1e6);
        let _ = writeln!(out, "{name}_count {cum}");
    }
}

#[derive(Default)]
pub struct Metrics {
    pub ok: AtomicU64,
    pub error_injected: AtomicU64,
    pub hang_injected: AtomicU64,
    pub rejected_queue_full: AtomicU64,
    pub rejected_queue_timeout: AtomicU64,
    pub rejected_rate_limit: AtomicU64,
    pub rejected_route_queue_full: AtomicU64,
    pub rejected_route_queue_timeout: AtomicU64,
    pub rejected_route_rate_limit: AtomicU64,
    pub not_found: AtomicU64,
    /// Network faults; these responses are also counted under their outcome above.
    pub network_reset: AtomicU64,
    pub network_truncated: AtomicU64,
    pub network_throttled: AtomicU64,
    /// Time from arrival to response, for requests that got a slot.
    pub latency: Histogram,
    /// Time spent waiting for a slot.
    pub queue_wait: Histogram,
}

impl Metrics {
    pub fn counters(&self) -> [(&'static str, u64); 10] {
        [
            ("ok", self.ok.load(SeqCst)),
            ("error_injected", self.error_injected.load(SeqCst)),
            ("hang_injected", self.hang_injected.load(SeqCst)),
            ("rejected_queue_full", self.rejected_queue_full.load(SeqCst)),
            ("rejected_queue_timeout", self.rejected_queue_timeout.load(SeqCst)),
            ("rejected_rate_limit", self.rejected_rate_limit.load(SeqCst)),
            ("rejected_route_queue_full", self.rejected_route_queue_full.load(SeqCst)),
            ("rejected_route_queue_timeout", self.rejected_route_queue_timeout.load(SeqCst)),
            ("rejected_route_rate_limit", self.rejected_route_rate_limit.load(SeqCst)),
            ("not_found", self.not_found.load(SeqCst)),
        ]
    }

    pub fn network_counters(&self) -> [(&'static str, u64); 3] {
        [
            ("reset", self.network_reset.load(SeqCst)),
            ("truncated", self.network_truncated.load(SeqCst)),
            ("throttled", self.network_throttled.load(SeqCst)),
        ]
    }

    pub fn render(&self, gate: &Gate, cfg: &Config) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        out.push_str(
            "# HELP chokepoint_requests_total Requests by outcome.\n# TYPE chokepoint_requests_total counter\n",
        );
        for (k, v) in self.counters() {
            let _ = writeln!(out, "chokepoint_requests_total{{outcome=\"{k}\"}} {v}");
        }
        let gauges = [
            ("chokepoint_in_flight", "Requests holding a slot.", gate.in_flight.load(SeqCst) as f64),
            ("chokepoint_queued", "Requests waiting for a slot.", gate.queued.load(SeqCst) as f64),
            (
                "chokepoint_config_max_concurrency",
                "Configured slot count (0 = unlimited).",
                cfg.capacity.max_concurrency as f64,
            ),
            ("chokepoint_config_queue_size", "Configured queue size.", cfg.capacity.queue_size as f64),
            ("chokepoint_config_rate_limit_rps", "Configured rate limit (0 = off).", cfg.rate_limit.rps),
        ];
        for (name, help, v) in gauges {
            let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {v}");
        }
        let limited: Vec<_> = cfg.routes.iter().filter(|r| r.has_limits()).collect();
        if !limited.is_empty() {
            let route_gauges: [RouteGauge; 3] = [
                ("chokepoint_route_in_flight", "Requests holding one of the route's own slots.", |r| {
                    r.state.gate.in_flight.load(SeqCst) as f64
                }),
                ("chokepoint_route_queued", "Requests waiting for one of the route's own slots.", |r| {
                    r.state.gate.queued.load(SeqCst) as f64
                }),
                ("chokepoint_route_config_max_concurrency", "Route slot count (0 = unlimited or none).", |r| {
                    r.state.max_concurrency.load(SeqCst) as f64
                }),
            ];
            for (name, help, value) in route_gauges {
                let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge");
                for r in &limited {
                    let label = r.key().replace('\\', "\\\\").replace('"', "\\\"");
                    let _ = writeln!(out, "{name}{{route=\"{label}\"}} {}", value(r));
                }
            }
        }
        out.push_str(
            "# HELP chokepoint_network_faults_total Responses with a network fault, by kind.\n\
             # TYPE chokepoint_network_faults_total counter\n",
        );
        for (k, v) in self.network_counters() {
            let _ = writeln!(out, "chokepoint_network_faults_total{{kind=\"{k}\"}} {v}");
        }
        self.latency.render(
            "chokepoint_response_seconds",
            "Arrival to response, for requests that got a slot.",
            &mut out,
        );
        self.queue_wait.render("chokepoint_queue_wait_seconds", "Time spent waiting for a slot.", &mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arc_swap::ArcSwap;
    use std::sync::Arc;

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

    async fn acquire<'a>(gate: &'a Gate, cfg: &ArcSwap<Config>) -> Result<(Permit<'a>, usize), GateError> {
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
        let (gate, cfg) = (Gate::default(), cfg(2, 0, 100));
        let (a, n1) = acquire(&gate, &cfg).await.unwrap();
        let (b, n2) = acquire(&gate, &cfg).await.unwrap();
        assert_eq!((n1, n2), (1, 2));
        assert_eq!(gate.in_flight.load(SeqCst), 2);
        drop((a, b));
        assert_eq!(gate.in_flight.load(SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn unlimited_when_max_is_zero() {
        let (gate, cfg) = (Gate::default(), cfg(0, 0, 100));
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
        let (gate, cfg) = (Gate::default(), cfg(1, 5, 100));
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
    fn latency_distributions() {
        assert_eq!(sample_ms(&Latency::None), 0.0);
        assert_eq!(sample_ms(&Latency::Fixed { ms: 7.0 }), 7.0);
        assert_eq!(sample_ms(&Latency::Uniform { min_ms: 3.0, max_ms: 3.0 }), 3.0);
        for _ in 0..1000 {
            let u = sample_ms(&Latency::Uniform { min_ms: 10.0, max_ms: 20.0 });
            assert!((10.0..=20.0).contains(&u));
            assert!(sample_ms(&Latency::Normal { mean_ms: 1.0, stddev_ms: 50.0 }) >= 0.0, "never negative");
        }

        let mut v: Vec<f64> =
            (0..20_000).map(|_| sample_ms(&Latency::Lognormal { median_ms: 40.0, p99_ms: 250.0 })).collect();
        v.sort_by(f64::total_cmp);
        let (median, p99) = (v[v.len() / 2], v[v.len() * 99 / 100]);
        assert!((34.0..46.0).contains(&median), "median {median}");
        assert!((190.0..320.0).contains(&p99), "p99 {p99}");
        assert_eq!(sample_ms(&Latency::Lognormal { median_ms: 40.0, p99_ms: 40.0 }), 40.0);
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

    #[test]
    fn metrics_render() {
        let m = Metrics::default();
        m.ok.fetch_add(3, SeqCst);
        m.rejected_rate_limit.fetch_add(1, SeqCst);
        m.latency.observe(Duration::from_millis(3));
        m.latency.observe(Duration::from_secs(2));
        m.latency.observe(Duration::from_secs(500));
        let gate = Gate::default();
        gate.queued.fetch_add(4, SeqCst);
        let out = m.render(&gate, &Config::default());

        for line in [
            "chokepoint_requests_total{outcome=\"ok\"} 3",
            "chokepoint_requests_total{outcome=\"rejected_rate_limit\"} 1",
            "chokepoint_queued 4",
            "chokepoint_config_max_concurrency 100",
            "chokepoint_response_seconds_bucket{le=\"0.001\"} 0",
            "chokepoint_response_seconds_bucket{le=\"0.005\"} 1",
            "chokepoint_response_seconds_bucket{le=\"2.5\"} 2",
            "chokepoint_response_seconds_bucket{le=\"120\"} 2",
            "chokepoint_response_seconds_bucket{le=\"+Inf\"} 3",
            "chokepoint_response_seconds_count 3",
            "chokepoint_response_seconds_sum 502.003",
            "chokepoint_queue_wait_seconds_count 0",
        ] {
            assert!(out.lines().any(|l| l == line), "missing line: {line}\n{out}");
        }
    }
}
