//! Counters, histograms and the Prometheus text served at /metrics.
//!
//! To add a counter, add a variant to `Outcome` or `NetFault` (and to its `ALL` list):
//! storage, /__admin/stats and /metrics follow from that.

use crate::config::{Config, Route};
use crate::sim::PodState;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
use std::time::Duration;

/// How a request ended. Every request is counted under exactly one outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    ErrorInjected,
    HangInjected,
    RejectedQueueFull,
    RejectedQueueTimeout,
    RejectedRateLimit,
    RejectedRouteQueueFull,
    RejectedRouteQueueTimeout,
    RejectedRouteRateLimit,
    NotFound,
    /// The client disconnected before a response was sent.
    ClientGone,
}

impl Outcome {
    /// In declaration order, which is also the storage index.
    pub const ALL: [Outcome; 11] = [
        Outcome::Ok,
        Outcome::ErrorInjected,
        Outcome::HangInjected,
        Outcome::RejectedQueueFull,
        Outcome::RejectedQueueTimeout,
        Outcome::RejectedRateLimit,
        Outcome::RejectedRouteQueueFull,
        Outcome::RejectedRouteQueueTimeout,
        Outcome::RejectedRouteRateLimit,
        Outcome::NotFound,
        Outcome::ClientGone,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::ErrorInjected => "error_injected",
            Outcome::HangInjected => "hang_injected",
            Outcome::RejectedQueueFull => "rejected_queue_full",
            Outcome::RejectedQueueTimeout => "rejected_queue_timeout",
            Outcome::RejectedRateLimit => "rejected_rate_limit",
            Outcome::RejectedRouteQueueFull => "rejected_route_queue_full",
            Outcome::RejectedRouteQueueTimeout => "rejected_route_queue_timeout",
            Outcome::RejectedRouteRateLimit => "rejected_route_rate_limit",
            Outcome::NotFound => "not_found",
            Outcome::ClientGone => "client_gone",
        }
    }
}

/// A network fault applied to a response; also counted under its outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetFault {
    Reset,
    Truncated,
    Throttled,
}

impl NetFault {
    pub const ALL: [NetFault; 3] = [NetFault::Reset, NetFault::Truncated, NetFault::Throttled];

    pub fn name(self) -> &'static str {
        match self {
            NetFault::Reset => "reset",
            NetFault::Truncated => "truncated",
            NetFault::Throttled => "throttled",
        }
    }
}

/// Timeline progress, shown as gauges.
#[derive(Debug, Clone, Copy, Default)]
pub struct TimelineGauges {
    pub running: bool,
    pub applied: usize,
    pub skipped: usize,
}

const BUCKETS_S: [f64; 15] = [0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0];

#[derive(Debug, Default)]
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
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} histogram");
        self.render_series(name, "", out);
    }

    /// The series lines only; `labels` is empty or like `route="GET /a",`.
    fn render_series(&self, name: &str, labels: &str, out: &mut String) {
        let mut cum = 0;
        for (i, b) in BUCKETS_S.iter().enumerate() {
            cum += self.buckets[i].load(SeqCst);
            let _ = writeln!(out, "{name}_bucket{{{labels}le=\"{b}\"}} {cum}");
        }
        cum += self.buckets[BUCKETS_S.len()].load(SeqCst);
        let _ = writeln!(out, "{name}_bucket{{{labels}le=\"+Inf\"}} {cum}");
        let braces = |l: &str| if l.is_empty() { String::new() } else { format!("{{{}}}", l.trim_end_matches(',')) };
        let _ = writeln!(out, "{name}_sum{} {}", braces(labels), self.sum_us.load(SeqCst) as f64 / 1e6);
        let _ = writeln!(out, "{name}_count{} {cum}", braces(labels));
    }
}

/// What happened to one route's requests. Lives in its `RouteState`, so it survives
/// config changes that keep the route.
#[derive(Debug, Default)]
pub struct RouteStats {
    outcomes: [AtomicU64; Outcome::ALL.len()],
    /// Requests per chosen response, by `CompiledResponse::index`: 0 is `default`, i + 1 is
    /// `responses[i]`. Plain atomics, so the hot path takes no lock and allocates nothing.
    responses: arc_swap::ArcSwap<Vec<AtomicU64>>,
    pub latency: Histogram,
    pub queue_wait: Histogram,
}

impl RouteStats {
    pub fn count(&self, o: Outcome) {
        self.outcomes[o as usize].fetch_add(1, SeqCst);
    }

    pub fn chose(&self, index: usize) {
        if let Some(c) = self.responses.load().get(index) {
            c.fetch_add(1, Relaxed);
        }
    }

    /// Makes room to count `n` responses. Called when a config is loaded, not per request.
    pub fn count_responses(&self, n: usize) {
        let current = self.responses.load();
        if current.len() < n {
            // shortcut: a request counted on the old list while it is copied is lost; this
            // happens only when a config change adds variants, so it is not worth a lock.
            let grown = (0..n).map(|i| AtomicU64::new(current.get(i).map_or(0, |c| c.load(Relaxed)))).collect();
            self.responses.store(Arc::new(grown));
        }
    }

    /// Outcomes that happened at least once.
    pub fn outcomes(&self) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        Outcome::ALL.into_iter().map(|o| (o.name(), self.outcomes[o as usize].load(SeqCst))).filter(|(_, n)| *n > 0)
    }

    /// Counts by label, for responses chosen at least once.
    pub fn responses(&self) -> BTreeMap<String, u64> {
        let label = |i: usize| if i == 0 { "default".to_string() } else { format!("responses[{}]", i - 1) };
        let counts = self.responses.load();
        counts.iter().enumerate().map(|(i, c)| (label(i), c.load(Relaxed))).filter(|(_, n)| *n > 0).collect()
    }
}

/// A Prometheus label value: backslash, quote and newline escaped.
fn label(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

impl Histogram {
    fn is_empty(&self) -> bool {
        self.buckets.iter().all(|b| b.load(SeqCst) == 0)
    }
}

#[derive(Default)]
pub struct Metrics {
    outcomes: [AtomicU64; Outcome::ALL.len()],
    faults: [AtomicU64; NetFault::ALL.len()],
    /// Time from arrival to response, for requests that got a slot.
    pub latency: Histogram,
    /// Time spent waiting for a slot.
    pub queue_wait: Histogram,
}

/// Name, help text and how to read the value from a route.
type RouteGauge = (&'static str, &'static str, fn(&Route) -> f64);
/// Name, metric type, help text and how to read the value from a pod.
type PodSeries = (&'static str, &'static str, &'static str, fn(&PodState) -> u64);

impl Metrics {
    pub fn count(&self, o: Outcome) {
        self.outcomes[o as usize].fetch_add(1, SeqCst);
    }

    pub fn fault(&self, f: NetFault) {
        self.faults[f as usize].fetch_add(1, SeqCst);
    }

    pub fn get(&self, o: Outcome) -> u64 {
        self.outcomes[o as usize].load(SeqCst)
    }

    pub fn fault_count(&self, f: NetFault) -> u64 {
        self.faults[f as usize].load(SeqCst)
    }

    pub fn counters(&self) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        Outcome::ALL.into_iter().map(|o| (o.name(), self.get(o)))
    }

    pub fn fault_counters(&self) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        NetFault::ALL.into_iter().map(|f| (f.name(), self.fault_count(f)))
    }

    pub fn render(&self, pods: &[Arc<PodState>], cfg: &Config, timeline: TimelineGauges) -> String {
        let sum = |f: fn(&PodState) -> usize| pods.iter().map(|p| f(p)).sum::<usize>() as f64;
        let mut out = String::new();
        out.push_str(
            "# HELP chokepoint_requests_total Requests by outcome.\n# TYPE chokepoint_requests_total counter\n",
        );
        for (k, v) in self.counters() {
            let _ = writeln!(out, "chokepoint_requests_total{{outcome=\"{k}\"}} {v}");
        }
        out.push_str(
            "# HELP chokepoint_network_faults_total Responses with a network fault, by kind.\n\
             # TYPE chokepoint_network_faults_total counter\n",
        );
        for (k, v) in self.fault_counters() {
            let _ = writeln!(out, "chokepoint_network_faults_total{{kind=\"{k}\"}} {v}");
        }

        let gauges = [
            ("chokepoint_in_flight", "Requests holding a slot, over all pods.", sum(|p| p.gate.in_flight.load(SeqCst))),
            ("chokepoint_queued", "Requests waiting for a slot, over all pods.", sum(|p| p.gate.queued.load(SeqCst))),
            ("chokepoint_config_pods", "Configured number of pods.", cfg.pods.count as f64),
            (
                "chokepoint_config_max_concurrency",
                "Configured slot count (0 = unlimited).",
                cfg.capacity.max_concurrency as f64,
            ),
            ("chokepoint_config_queue_size", "Configured queue size.", cfg.capacity.queue_size as f64),
            ("chokepoint_config_rate_limit_rps", "Configured rate limit (0 = off).", cfg.rate_limit.rps),
            ("chokepoint_timeline_running", "1 while a timeline is running.", f64::from(u8::from(timeline.running))),
            (
                "chokepoint_timeline_applied_steps",
                "Timeline steps applied since it last started.",
                timeline.applied as f64,
            ),
            (
                "chokepoint_timeline_skipped_steps",
                "Timeline steps skipped because they did not apply.",
                timeline.skipped as f64,
            ),
        ];
        for (name, help, v) in gauges {
            let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {v}");
        }

        if pods.len() > 1 {
            let pod_series: [PodSeries; 3] = [
                ("chokepoint_pod_in_flight", "gauge", "Requests holding one of the pod's slots.", |p| {
                    p.gate.in_flight.load(SeqCst) as u64
                }),
                ("chokepoint_pod_queued", "gauge", "Requests waiting for one of the pod's slots.", |p| {
                    p.gate.queued.load(SeqCst) as u64
                }),
                ("chokepoint_pod_requests_total", "counter", "Requests the load balancer sent to the pod.", |p| {
                    p.requests.load(SeqCst)
                }),
            ];
            for (name, kind, help, value) in pod_series {
                let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
                for (i, p) in pods.iter().enumerate() {
                    let _ = writeln!(out, "{name}{{pod=\"{i}\"}} {}", value(p));
                }
            }
        }

        let limited: Vec<&Route> = cfg.routes.iter().filter(|r| r.has_limits()).collect();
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
                    let _ = writeln!(out, "{name}{{route=\"{}\"}} {}", label(&r.key()), value(r));
                }
            }
        }

        // Per route: series appear once the route has seen a request.
        let _ = writeln!(
            out,
            "# HELP chokepoint_route_requests_total Requests by route and outcome.\n\
             # TYPE chokepoint_route_requests_total counter"
        );
        for r in &cfg.routes {
            for (o, n) in r.state.stats.outcomes() {
                let _ = writeln!(
                    out,
                    "chokepoint_route_requests_total{{route=\"{}\",outcome=\"{o}\"}} {n}",
                    label(&r.key())
                );
            }
        }
        let _ = writeln!(
            out,
            "# HELP chokepoint_route_responses_total Requests by route and the response chosen for them.\n\
             # TYPE chokepoint_route_responses_total counter"
        );
        for r in &cfg.routes {
            for (resp, n) in r.state.stats.responses() {
                let _ = writeln!(
                    out,
                    "chokepoint_route_responses_total{{route=\"{}\",response=\"{}\"}} {n}",
                    label(&r.key()),
                    label(&resp)
                );
            }
        }
        let name = "chokepoint_route_response_seconds";
        let _ = writeln!(
            out,
            "# HELP {name} Arrival to response by route, for requests that got a slot.\n# TYPE {name} histogram"
        );
        for r in cfg.routes.iter().filter(|r| !r.state.stats.latency.is_empty()) {
            r.state.stats.latency.render_series(name, &format!("route=\"{}\",", label(&r.key())), &mut out);
        }
        let name = "chokepoint_route_queue_wait_seconds";
        let _ = writeln!(out, "# HELP {name} Time spent waiting for a slot, by route.\n# TYPE {name} histogram");
        for r in cfg.routes.iter().filter(|r| !r.state.stats.queue_wait.is_empty()) {
            r.state.stats.queue_wait.render_series(name, &format!("route=\"{}\",", label(&r.key())), &mut out);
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

    #[test]
    fn names_follow_storage_order() {
        for (i, o) in Outcome::ALL.iter().enumerate() {
            assert_eq!(*o as usize, i, "{}", o.name());
        }
        for (i, f) in NetFault::ALL.iter().enumerate() {
            assert_eq!(*f as usize, i, "{}", f.name());
        }
    }

    #[test]
    fn render() {
        let m = Metrics::default();
        for _ in 0..3 {
            m.count(Outcome::Ok);
        }
        m.count(Outcome::RejectedRateLimit);
        m.fault(NetFault::Truncated);
        m.latency.observe(Duration::from_millis(3));
        m.latency.observe(Duration::from_secs(2));
        m.latency.observe(Duration::from_secs(500));
        let pods = vec![Arc::new(PodState::default())];
        pods[0].gate.queued.fetch_add(4, SeqCst);
        let out = m.render(&pods, &Config::default(), TimelineGauges { running: true, applied: 2, skipped: 1 });

        for line in [
            "chokepoint_requests_total{outcome=\"ok\"} 3",
            "chokepoint_requests_total{outcome=\"rejected_rate_limit\"} 1",
            "chokepoint_requests_total{outcome=\"not_found\"} 0",
            "chokepoint_network_faults_total{kind=\"truncated\"} 1",
            "chokepoint_queued 4",
            "chokepoint_config_max_concurrency 100",
            "chokepoint_timeline_running 1",
            "chokepoint_timeline_applied_steps 2",
            "chokepoint_timeline_skipped_steps 1",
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
