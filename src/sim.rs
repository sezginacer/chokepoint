//! The parts that make the mock behave like a service with limited capacity:
//! a concurrency gate with a bounded queue, a token-bucket rate limiter,
//! latency sampling, and Prometheus metrics.

use crate::config::{Config, Latency, LoadStep, RateLimit};
use arc_swap::ArcSwap;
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

#[derive(Default)]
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

    /// Waits for a slot. Reads the limits live, so admin changes apply to waiting requests too.
    pub async fn acquire(&self, cfg: &ArcSwap<Config>) -> Result<(Permit<'_>, usize), GateError> {
        let cap = cfg.load().capacity.clone();
        if let Some(n) = self.try_take(cap.max_concurrency) {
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
            if let Some(n) = self.try_take(cfg.load().capacity.max_concurrency) {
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

// ---------- rate limit ----------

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
                rand::Rng::random_range(&mut rng, min_ms..=max_ms)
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
    pub not_found: AtomicU64,
    /// Time from arrival to response, for requests that got a slot.
    pub latency: Histogram,
    /// Time spent waiting for a slot.
    pub queue_wait: Histogram,
}

impl Metrics {
    pub fn counters(&self) -> [(&'static str, u64); 7] {
        [
            ("ok", self.ok.load(SeqCst)),
            ("error_injected", self.error_injected.load(SeqCst)),
            ("hang_injected", self.hang_injected.load(SeqCst)),
            ("rejected_queue_full", self.rejected_queue_full.load(SeqCst)),
            ("rejected_queue_timeout", self.rejected_queue_timeout.load(SeqCst)),
            ("rejected_rate_limit", self.rejected_rate_limit.load(SeqCst)),
            ("not_found", self.not_found.load(SeqCst)),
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
        self.latency.render(
            "chokepoint_response_seconds",
            "Arrival to response, for requests that got a slot.",
            &mut out,
        );
        self.queue_wait.render("chokepoint_queue_wait_seconds", "Time spent waiting for a slot.", &mut out);
        out
    }
}
