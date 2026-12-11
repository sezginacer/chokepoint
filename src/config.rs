use crate::response::{self, CompiledRoute};
use crate::sim::RouteState;
use crate::timeline::Timeline;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;

/// Whole service configuration. Every field has a default, so a config file
/// (or a PATCH body) only needs to mention what it changes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Only read at startup; changing it at runtime has no effect.
    pub listen: String,
    pub capacity: Capacity,
    pub rate_limit: RateLimit,
    /// Extra latency added when the number of in-flight requests is high.
    pub load_curve: Vec<LoadStep>,
    /// Default latency for routes that do not override it.
    pub latency: Latency,
    /// Default error injection for routes that do not override it.
    pub errors: Errors,
    /// Default network faults for routes that do not override them.
    pub network: Network,
    /// The service as several pods behind a load balancer; `capacity` then applies per pod.
    pub pods: Pods,
    /// What a worker does when its client disconnects: stop at once, or finish the work.
    pub abandoned_requests: Abandoned,
    /// Print one line per request to stdout: route, pod, response, outcome, timings.
    pub log_requests: bool,
    /// `text` (one readable line) or `json` (one JSON object per line).
    pub log_format: LogFormat,
    /// Makes random draws repeatable: with a route's `random_key`, across runs; without,
    /// for requests sent one at a time.
    pub seed: Option<u64>,
    pub routes: Vec<Route>,
    /// Config changes applied at set times after the timeline starts.
    pub timeline: Timeline,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0:8080".into(),
            capacity: Capacity::default(),
            rate_limit: RateLimit::default(),
            load_curve: vec![],
            latency: Latency::default(),
            errors: Errors::default(),
            network: Network::default(),
            pods: Pods::default(),
            abandoned_requests: Abandoned::Cancel,
            log_requests: false,
            log_format: LogFormat::Text,
            seed: None,
            routes: vec![],
            timeline: Timeline::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Capacity {
    /// Requests processed at the same time. 0 = unlimited.
    pub max_concurrency: usize,
    /// Requests allowed to wait when all slots are busy. Beyond this: reject at once.
    pub queue_size: usize,
    /// Longest wait in the queue before rejecting. 0 = wait forever.
    pub queue_timeout_ms: u64,
    pub reject_status: u16,
}

impl Default for Capacity {
    fn default() -> Self {
        Self { max_concurrency: 100, queue_size: 1000, queue_timeout_ms: 1000, reject_status: 503 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RateLimit {
    /// Accepted requests per second. 0 = off.
    pub rps: f64,
    /// Bucket size. 0 = same as rps.
    pub burst: f64,
    pub status: u16,
}

impl Default for RateLimit {
    fn default() -> Self {
        Self { rps: 0.0, burst: 0.0, status: 429 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoadStep {
    /// Applies when in-flight requests (this one included) are above this number.
    pub above_inflight: usize,
    pub extra_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "dist", rename_all = "snake_case")]
pub enum Latency {
    None,
    Fixed {
        ms: f64,
    },
    Uniform {
        min_ms: f64,
        max_ms: f64,
    },
    Normal {
        mean_ms: f64,
        stddev_ms: f64,
    },
    /// Long-tailed, like most real services. Give the median and the p99 you want.
    Lognormal {
        median_ms: f64,
        p99_ms: f64,
    },
}

impl Default for Latency {
    fn default() -> Self {
        Latency::Fixed { ms: 20.0 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Errors {
    /// Share of requests answered with `error_status` (0.0 - 1.0).
    pub error_rate: f64,
    pub error_status: u16,
    pub error_body: String,
    /// Share of requests that hang for `hang_ms` while holding a slot, then get 504.
    pub hang_rate: f64,
    pub hang_ms: u64,
}

impl Default for Errors {
    fn default() -> Self {
        Self {
            error_rate: 0.0,
            error_status: 500,
            error_body: r#"{"error":"injected failure"}"#.into(),
            hang_rate: 0.0,
            hang_ms: 60_000,
        }
    }
}

/// How the request log writes a line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    #[default]
    Text,
    Json,
}

/// What happens to a request whose client disconnects before the response.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Abandoned {
    /// The slot is freed at once.
    #[default]
    Cancel,
    /// The simulated work runs to the end and keeps its slot, as in most real servers.
    /// Timeouts and retries then cost capacity, which is what makes retry storms hurt.
    Finish,
}

/// The service as `count` pods behind a load balancer. Each pod has its own slots and
/// queue (`capacity` is per pod); `overrides` make single pods slow, faulty or smaller.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Pods {
    pub count: usize,
    pub balancer: Balancer,
    pub overrides: Vec<PodOverride>,
}

impl Default for Pods {
    fn default() -> Self {
        Self { count: 1, balancer: Balancer::RoundRobin, overrides: vec![] }
    }
}

impl Pods {
    pub fn override_for(&self, pod: usize) -> Option<&PodOverride> {
        self.overrides.iter().find(|o| o.pod == pod)
    }

    /// The capacity of one pod: its override, or the service-wide setting.
    pub fn capacity<'a>(&'a self, pod: usize, default: &'a Capacity) -> &'a Capacity {
        self.override_for(pod).and_then(|o| o.capacity.as_ref()).unwrap_or(default)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Balancer {
    RoundRobin,
    Random,
    LeastConnections,
}

/// Settings for one pod (numbered from 0) that replace the service-wide ones.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PodOverride {
    pub pod: usize,
    #[serde(default)]
    pub latency: Option<Latency>,
    #[serde(default)]
    pub errors: Option<Errors>,
    #[serde(default)]
    pub network: Option<Network>,
    #[serde(default)]
    pub capacity: Option<Capacity>,
}

pub const MAX_PODS: usize = 1024;

fn check_pods(p: &Pods) -> Result<(), String> {
    if p.count == 0 || p.count > MAX_PODS {
        return Err(format!("pods.count must be 1 to {MAX_PODS}, got {}", p.count));
    }
    for (i, o) in p.overrides.iter().enumerate() {
        if o.pod >= p.count {
            return Err(format!(
                "pods.overrides[{i}]: pod {} does not exist; pods are numbered 0 to {}",
                o.pod,
                p.count - 1
            ));
        }
        if p.overrides[..i].iter().any(|e| e.pod == o.pod) {
            return Err(format!("pods.overrides[{i}]: pod {} is listed twice", o.pod));
        }
        let what = format!("pods.overrides[{i}] (pod {})", o.pod);
        if let Some(l) = &o.latency {
            check_latency(l).map_err(|e| format!("{what}: {e}"))?;
        }
        if let Some(e) = &o.errors {
            check_errors(e).map_err(|e| format!("{what}: {e}"))?;
        }
        if let Some(n) = &o.network {
            check_network(n).map_err(|e| format!("{what}: {e}"))?;
        }
        if let Some(c) = &o.capacity {
            check_capacity(&format!("{what} capacity"), c)?;
        }
    }
    Ok(())
}

/// Faults in how a response is delivered, rather than in what it says.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Network {
    /// Share of responses where the connection is closed before anything is sent.
    pub reset_rate: f64,
    /// Share of responses where the headers and half of the body are sent, then the
    /// connection is closed.
    pub truncate_rate: f64,
    /// Body speed limit in bytes per second (0 = unlimited). Headers are sent at once.
    pub bytes_per_sec: u64,
}

fn check_network(n: &Network) -> Result<(), String> {
    check_rate("reset_rate", n.reset_rate)?;
    check_rate("truncate_rate", n.truncate_rate)?;
    if n.reset_rate + n.truncate_rate > 1.0 {
        return Err("reset_rate + truncate_rate must not exceed 1".into());
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Route {
    /// Shown instead of `METHOD /path when {...}` in metrics, stats and the request log.
    pub name: Option<String>,
    /// None or "*" = any method.
    pub method: Option<String>,
    /// Segments: literal, `:name` (captured, usable as {{name}}), or a final `*`.
    pub path: String,
    /// Conditions the request must also meet for this route to match, like a variant's
    /// `when`. Lets several routes share a path, e.g. one per SOAP action.
    pub when: Option<serde_json::Map<String, serde_json::Value>>,
    /// A template, e.g. '{{body.orderId}}': requests with the same value get the same
    /// variant, latency, faults and generated values.
    pub random_key: Option<String>,
    pub status: u16,
    pub content_type: String,
    /// Header values are templates too (rendered without escaping; unsafe results are dropped).
    pub headers: HashMap<String, String>,
    /// A template, see `template.rs`: {{path.id}}, {{query.page}}, {{header.x-tenant}},
    /// {{body.order.items[0].sku | json}}, {{body}}, {{method}}, {{now_ms}}, {{uuid}} ...
    pub body: String,
    /// A file whose content replaces `body`, relative to the config file. Read when the
    /// file is loaded; refused through the admin API, which must not read host files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_file: Option<String>,
    pub latency: Option<Latency>,
    pub errors: Option<Errors>,
    pub network: Option<Network>,
    /// Request headers copied to the response when present, e.g. [x-request-id].
    pub echo_headers: Vec<String>,
    /// Alternative responses: the first variant whose `when` matches, else one of the
    /// variants with a `weight`, else the route's own response.
    pub responses: Vec<Variant>,
    /// This route's own slots and queue, checked before the service-wide ones.
    pub capacity: Option<Capacity>,
    /// This route's own rate limit, checked before the service-wide one.
    pub rate_limit: Option<RateLimit>,
    /// Built by `Config::validate`.
    #[serde(skip)]
    pub compiled: Option<Arc<CompiledRoute>>,
    /// Live counters for `capacity` and `rate_limit`, see `Config::carry_over_route_state`.
    #[serde(skip)]
    pub state: Arc<RouteState>,
}

impl Route {
    /// Identifies a route across config changes and in metrics, stats and the log: its
    /// `name`, else method, path and `when`, e.g. `POST /soap when {"header.soapaction":"Register"}`.
    pub fn key(&self) -> String {
        if let Some(n) = &self.name {
            return n.clone();
        }
        let method = self.method.as_deref().unwrap_or("*").to_ascii_uppercase();
        match &self.when {
            None => format!("{method} {}", self.path),
            Some(w) => format!("{method} {} when {}", self.path, serde_json::Value::Object(w.clone())),
        }
    }

    pub fn has_limits(&self) -> bool {
        self.capacity.is_some() || self.rate_limit.as_ref().is_some_and(|r| r.rps > 0.0)
    }
}

/// One alternative response of a route. Missing fields come from the route;
/// `headers` are added to (and override) the route's headers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Variant {
    /// Conditions on the request, all of which must hold, e.g. { body.amount: { gt: 100 } }.
    pub when: Option<serde_json::Map<String, serde_json::Value>>,
    /// Relative chance among the variants without `when`.
    pub weight: Option<f64>,
    pub status: Option<u16>,
    pub content_type: Option<String>,
    pub headers: HashMap<String, String>,
    pub body: Option<String>,
    /// Like the route's `body_file`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_file: Option<String>,
    pub latency: Option<Latency>,
}

impl Default for Route {
    fn default() -> Self {
        Self {
            name: None,
            method: None,
            path: "/*".into(),
            when: None,
            random_key: None,
            status: 200,
            content_type: "application/json".into(),
            headers: HashMap::new(),
            body: "{}".into(),
            body_file: None,
            latency: None,
            errors: None,
            network: None,
            echo_headers: vec![],
            responses: vec![],
            capacity: None,
            rate_limit: None,
            compiled: None,
            state: Arc::default(),
        }
    }
}

fn check_rate(name: &str, v: f64) -> Result<(), String> {
    if (0.0..=1.0).contains(&v) { Ok(()) } else { Err(format!("{name} must be between 0 and 1, got {v}")) }
}

pub(crate) fn check_status(name: &str, v: u16) -> Result<(), String> {
    if (100..=999).contains(&v) { Ok(()) } else { Err(format!("{name} is not a valid HTTP status: {v}")) }
}

pub(crate) fn check_latency(l: &Latency) -> Result<(), String> {
    match *l {
        Latency::None => Ok(()),
        Latency::Fixed { ms } if ms >= 0.0 => Ok(()),
        Latency::Uniform { min_ms, max_ms } if min_ms >= 0.0 && max_ms >= min_ms => Ok(()),
        Latency::Normal { mean_ms, stddev_ms } if mean_ms >= 0.0 && stddev_ms >= 0.0 => Ok(()),
        Latency::Lognormal { median_ms, p99_ms } if median_ms > 0.0 && p99_ms >= median_ms => Ok(()),
        _ => Err(format!("invalid latency settings: {l:?}")),
    }
}

fn check_capacity(name: &str, c: &Capacity) -> Result<(), String> {
    check_status(&format!("{name}.reject_status"), c.reject_status)
}

fn check_rate_limit(name: &str, rl: &RateLimit) -> Result<(), String> {
    check_status(&format!("{name}.status"), rl.status)?;
    if rl.rps < 0.0 || rl.burst < 0.0 {
        return Err(format!("{name} values must not be negative"));
    }
    Ok(())
}

fn check_errors(e: &Errors) -> Result<(), String> {
    check_rate("error_rate", e.error_rate)?;
    check_rate("hang_rate", e.hang_rate)?;
    check_status("error_status", e.error_status)?;
    if e.error_rate + e.hang_rate > 1.0 {
        return Err("error_rate + hang_rate must not exceed 1".into());
    }
    Ok(())
}

/// `/metrics` and `/__admin/...` belong to the admin API, which answers them before any
/// route, so a route there would never match.
pub fn is_admin_path(path: &str) -> bool {
    let p = path.trim_matches('/');
    p == "metrics" || p == "__admin" || p.starts_with("__admin/")
}

impl Config {
    /// Checks values and sorts the load curve. Call before using a new config.
    pub fn validate(mut self) -> Result<Self, String> {
        check_capacity("capacity", &self.capacity)?;
        check_rate_limit("rate_limit", &self.rate_limit)?;
        check_latency(&self.latency)?;
        check_errors(&self.errors)?;
        check_network(&self.network)?;
        check_pods(&self.pods)?;
        for (i, r) in self.routes.iter().enumerate() {
            if let Some(n) = &r.name {
                if n.trim().is_empty() || n.chars().any(char::is_control) {
                    return Err(format!("route {}: name must be non-empty text on one line", r.path));
                }
                if self.routes.iter().enumerate().any(|(j, o)| j != i && o.key() == *n) {
                    return Err(format!("route name '{n}' is used by another route"));
                }
            }
        }
        for r in &mut self.routes {
            if r.body_file.is_some() || r.responses.iter().any(|v| v.body_file.is_some()) {
                return Err(format!("route {}: body_file can only be used in a config file", r.path));
            }
            if !r.path.starts_with('/') {
                return Err(format!("route path must start with '/': {}", r.path));
            }
            if is_admin_path(&r.path) {
                return Err(format!("route path {} is reserved for chokepoint's admin API", r.path));
            }
            if let Some(c) = &r.capacity {
                check_capacity(&format!("route {} capacity", r.path), c)?;
            }
            if let Some(rl) = &r.rate_limit {
                check_rate_limit(&format!("route {} rate_limit", r.path), rl)?;
            }
            r.state.max_concurrency.store(r.capacity.as_ref().map_or(0, |c| c.max_concurrency), SeqCst);
            if let Some(l) = &r.latency {
                check_latency(l)?;
            }
            if let Some(e) = &r.errors {
                check_errors(e)?;
            }
            if let Some(n) = &r.network {
                check_network(n).map_err(|e| format!("route {} network: {e}", r.path))?;
            }
            r.compiled = Some(Arc::new(response::compile_route(r)?));
            r.state.stats.count_responses(1 + r.responses.len());
        }
        self.load_curve.sort_by_key(|s| s.above_inflight);
        let mut timeline = std::mem::take(&mut self.timeline);
        timeline.check(&self)?;
        self.timeline = timeline;
        Ok(self)
    }

    /// This config with `patch` merged in (JSON merge patch), validated.
    pub fn patched(&self, patch: serde_json::Value) -> Result<Config, String> {
        let mut v = serde_json::to_value(self).map_err(|e| e.to_string())?;
        merge(&mut v, patch);
        serde_json::from_value::<Config>(v).map_err(|e| e.to_string()).and_then(Config::validate)
    }
}

impl Config {
    /// Replaces every `body_file` with the file's content, `dir` being the config file's folder.
    pub fn read_body_files(&mut self, dir: &std::path::Path) -> Result<(), String> {
        let read = |f: &str| {
            std::fs::read_to_string(dir.join(f)).map_err(|e| format!("body_file {}: {e}", dir.join(f).display()))
        };
        for r in &mut self.routes {
            if let Some(f) = r.body_file.take() {
                r.body = read(&f)?;
            }
            for v in &mut r.responses {
                if let Some(f) = v.body_file.take() {
                    v.body = Some(read(&f)?);
                }
            }
        }
        Ok(())
    }

    /// Gives each route the live state of the same route (same `key`) in `old`, so that
    /// in-flight counts, queues and rate-limit tokens survive a config change. New
    /// limits take effect at once, also for requests already waiting.
    pub fn carry_over_route_state(&mut self, old: &Config) {
        for r in &mut self.routes {
            let key = r.key();
            if let Some(o) = old.routes.iter().find(|o| o.key() == key) {
                r.state = o.state.clone();
            }
            r.state.stats.count_responses(1 + r.responses.len());
            r.state.max_concurrency.store(r.capacity.as_ref().map_or(0, |c| c.max_concurrency), SeqCst);
        }
    }
}

/// Merges `patch` into `base` (JSON merge patch: objects merge, everything else replaces).
pub fn merge(base: &mut serde_json::Value, patch: serde_json::Value) {
    match (base, patch) {
        (serde_json::Value::Object(b), serde_json::Value::Object(p)) => {
            for (k, v) in p {
                if v.is_null() {
                    b.remove(&k);
                } else {
                    merge(b.entry(k).or_insert(serde_json::Value::Null), v);
                }
            }
        }
        (b, p) => *b = p,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::template::Escape;

    fn from_yaml(y: &str) -> Result<Config, String> {
        yaml_serde::from_str::<Config>(y).map_err(|e| e.to_string()).and_then(Config::validate)
    }

    fn err(y: &str) -> String {
        from_yaml(y).expect_err("should be rejected")
    }

    #[test]
    fn defaults_and_example_config_are_valid() {
        let c = Config::default().validate().unwrap();
        assert_eq!(c.capacity.max_concurrency, 100);
        let example = from_yaml(include_str!("../config.yaml")).unwrap();
        assert_eq!(example.routes.len(), 3);
        assert!(example.routes.iter().all(|r| r.compiled.is_some()));
    }

    #[test]
    fn rejects_bad_values() {
        let cases = [
            ("errors: { error_rate: 1.5 }", "error_rate"),
            ("errors: { hang_rate: -0.1 }", "hang_rate"),
            ("errors: { error_rate: 0.6, hang_rate: 0.6 }", "must not exceed 1"),
            ("errors: { error_status: 42 }", "error_status"),
            ("capacity: { reject_status: 1000 }", "reject_status"),
            ("rate_limit: { rps: -1 }", "negative"),
            ("rate_limit: { status: 0 }", "rate_limit.status"),
            ("latency: { dist: uniform, min_ms: 10, max_ms: 5 }", "invalid latency"),
            ("latency: { dist: lognormal, median_ms: 50, p99_ms: 10 }", "invalid latency"),
            ("latency: { dist: lognormal, median_ms: 0, p99_ms: 10 }", "invalid latency"),
            ("latency: { dist: fixed, ms: -1 }", "invalid latency"),
            ("latency: { dist: normal, mean_ms: 5, stddev_ms: -1 }", "invalid latency"),
            ("routes: [{ path: nope }]", "must start with '/'"),
            ("routes: [{ path: /a, status: 99 }]", "route /a status is not a valid HTTP status"),
            ("routes: [{ path: /a, responses: [{ status: 201 }] }]", "needs 'when' or 'weight'"),
            ("routes: [{ path: /a, responses: [{ weight: 1, when: { method: GET } }] }]", "not both"),
            ("routes: [{ path: /a, responses: [{ weight: 0 }] }]", "positive number"),
            ("routes: [{ path: /a, responses: [{ weight: 1, status: 42 }] }]", "responses[0] status"),
            ("routes: [{ path: /a, responses: [{ weight: 1, body: '{{nope}}' }] }]", "responses[0] body"),
            ("routes: [{ path: /a, responses: [{ when: {}, status: 201 }] }]", "at least one condition"),
            ("routes: [{ path: /a, responses: [{ when: { body.x: { between: 1 } } }] }]", "unknown matcher"),
            ("routes: [{ path: /a, responses: [{ when: { body.x: { gt: abc } } }] }]", "needs a number"),
            ("routes: [{ path: /a, responses: [{ when: { body.x: { in: [] } } }] }]", "list of 1 to"),
            ("routes: [{ path: /a, responses: [{ when: { body.x: [1, 2] } }] }]", "use { in: [...] }"),
            ("routes: [{ path: /a, responses: [{ when: { body.x: { matches: '(' } } }] }]", "bad regular expression"),
            ("routes: [{ path: /a, responses: [{ when: { body.x: { matches: 5 } } }] }]", "quoted regular expression"),
            ("routes: [{ path: /a, responses: [{ when: { body.x: { exists: 1 } } }] }]", "true or false"),
            ("routes: [{ path: /a, responses: [{ when: { uuid: x } }] }]", "is a generator"),
            ("routes: [{ path: /a, responses: [{ when: { path.id: x } }] }]", "no ':id' segment"),
            ("routes: [{ path: /a, responses: [{ weight: 1, content_type: \"a\\nb\" }] }]", "bad content_type"),
            ("routes: [{ path: /a, echo_headers: ['bad name'] }]", "bad echo_headers name"),
            ("network: { reset_rate: 2 }", "reset_rate"),
            ("network: { reset_rate: 0.6, truncate_rate: 0.6 }", "must not exceed 1"),
            ("network: { bytes_per_sec: -1 }", "invalid type"),
            ("routes: [{ path: /a, network: { truncate_rate: -1 } }]", "route /a network: truncate_rate"),
            ("routes: [{ path: /a, latency: { dist: fixed, ms: -5 } }]", "invalid latency"),
            ("routes: [{ path: /a, errors: { error_rate: 2 } }]", "error_rate"),
            ("routes: [{ path: /a, headers: { 'bad name': x } }]", "bad header name"),
            ("routes: [{ path: /a, headers: { X-A: \"a\\nb\" } }]", "bad header value"),
            ("routes: [{ path: /a, headers: { X-A: '{{nope}}' } }]", "route /a header X-A"),
            ("routes: [{ path: /a/:id, body: '{{path.other}}' }]", "route /a/:id body"),
            ("capacity: { max_concurrncy: 3 }", "unknown field"),
            ("nonsense: true", "unknown field"),
        ];
        for (yaml, expected) in cases {
            let e = err(yaml);
            assert!(e.contains(expected), "{yaml}\n  expected '{expected}' in: {e}");
        }
    }

    #[test]
    fn sorts_load_curve_and_picks_escape_mode() {
        let c = from_yaml(
            "load_curve: [{ above_inflight: 50, extra_ms: 9 }, { above_inflight: 5, extra_ms: 1 }]\n\
             routes:\n  - { path: /j }\n  - { path: /t, content_type: text/plain }\n  - { path: /p, content_type: application/problem+json }",
        )
        .unwrap();
        assert_eq!(c.load_curve.iter().map(|s| s.above_inflight).collect::<Vec<_>>(), [5, 50]);
        let modes: Vec<_> = c.routes.iter().map(|r| r.compiled.as_ref().unwrap().default.escape).collect();
        assert_eq!(modes, [Escape::Json, Escape::None, Escape::Json]);
    }

    #[test]
    fn compiles_templated_headers() {
        let c = from_yaml("routes: [{ path: /a, headers: { X-Id: '{{uuid}}', X-Static: fixed } }]").unwrap();
        let compiled = c.routes[0].compiled.as_ref().unwrap();
        assert_eq!(compiled.default.headers.len(), 2);
    }

    #[test]
    fn merge_patch() {
        let mut base = serde_json::json!({ "a": { "b": 1, "c": 2 }, "list": [1, 2], "gone": true });
        merge(&mut base, serde_json::json!({ "a": { "b": 10 }, "list": [3], "gone": null, "new": "x" }));
        assert_eq!(base, serde_json::json!({ "a": { "b": 10, "c": 2 }, "list": [3], "new": "x" }));

        let mut scalar = serde_json::json!(1);
        merge(&mut scalar, serde_json::json!({ "k": 1 }));
        assert_eq!(scalar, serde_json::json!({ "k": 1 }));
    }

    #[test]
    fn serialises_without_compiled_state() {
        let c = from_yaml("routes: [{ path: /a, body: '{{uuid}}' }]").unwrap();
        let v = serde_json::to_value(&c).unwrap();
        assert!(v["routes"][0].get("compiled").is_none());
        let back: Config = serde_json::from_value(v).unwrap();
        assert!(back.validate().is_ok());
    }

    #[test]
    fn route_limits() {
        for (yaml, expected) in [
            ("routes: [{ path: /a, capacity: { reject_status: 7 } }]", "route /a capacity.reject_status"),
            ("routes: [{ path: /a, rate_limit: { status: 7 } }]", "route /a rate_limit.status"),
            ("routes: [{ path: /a, rate_limit: { rps: -1 } }]", "must not be negative"),
            ("routes: [{ path: /a, capacity: { slots: 1 } }]", "unknown field"),
        ] {
            let e = err(yaml);
            assert!(e.contains(expected), "{yaml}\n  expected '{expected}' in: {e}");
        }
        let c = from_yaml(
            "routes:
               - { method: post, path: /a, capacity: { max_concurrency: 4 } }
               - { path: /b, rate_limit: { rps: 0 } }
               - { path: /c, rate_limit: { rps: 5 } }",
        )
        .unwrap();
        assert_eq!(c.routes[0].key(), "POST /a");
        assert_eq!(c.routes[1].key(), "* /b");
        assert_eq!(c.routes.iter().map(Route::has_limits).collect::<Vec<_>>(), [true, false, true]);
        assert_eq!(c.routes[0].state.max_concurrency.load(SeqCst), 4);
    }

    #[test]
    fn carry_over_route_state() {
        let old = from_yaml("routes: [{ path: /a, capacity: { max_concurrency: 1 } }, { path: /gone }]").unwrap();
        old.routes[0].state.gate.in_flight.store(1, SeqCst);
        let mut new =
            from_yaml("routes: [{ path: /a, capacity: { max_concurrency: 3 } }, { method: GET, path: /a }]").unwrap();
        new.carry_over_route_state(&old);
        assert!(Arc::ptr_eq(&new.routes[0].state, &old.routes[0].state), "same key keeps its state");
        assert_eq!(new.routes[0].state.gate.in_flight.load(SeqCst), 1);
        assert_eq!(new.routes[0].state.max_concurrency.load(SeqCst), 3, "new limit applies");
        assert!(!Arc::ptr_eq(&new.routes[1].state, &old.routes[0].state), "GET /a is another route");
    }

    #[test]
    fn timeline_steps_are_checked_and_sorted() {
        let c = from_yaml(
            "timeline:
               autostart: false
               steps:
                 - { at: 2m, reset: true }
                 - { at: 30s, patch: { capacity: { max_concurrency: 5 } } }",
        )
        .unwrap();
        assert_eq!(c.timeline.steps.iter().map(|s| s.at.to_string()).collect::<Vec<_>>(), ["30s", "120s"]);
        let back: Config = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
        assert_eq!(back.timeline.steps[1].at, c.timeline.steps[1].at, "round-trips through JSON");

        for (yaml, expected) in [
            ("timeline: { steps: [{ at: 1s }] }", "needs 'patch' or 'reset: true'"),
            ("timeline: { steps: [{ at: 1s, reset: true, patch: {} }] }", "not both"),
            ("timeline: { steps: [{ at: 1s, patch: 5 }] }", "patch must be an object"),
            ("timeline: { steps: [{ at: 1s, patch: { listen: x } }] }", "cannot change 'listen'"),
            ("timeline: { steps: [{ at: 1s, patch: { timeline: {} } }] }", "cannot change 'timeline'"),
            (
                "timeline: { steps: [{ at: 1s, patch: { errors: { error_rate: 2 } } }] }",
                "timeline step 1 (at 1s): error_rate",
            ),
            (
                "timeline: { steps: [{ at: 1s, patch: { capacity: { max_concurrency: 2 } } }, { at: 2s, patch: { capacity: { bogus: 1 } } }] }",
                "timeline step 2 (at 2s): unknown field",
            ),
            ("timeline: { steps: [{ at: soon, reset: true }] }", "bad duration"),
        ] {
            let e = err(yaml);
            assert!(e.contains(expected), "{yaml}\n  expected '{expected}' in: {e}");
        }
    }

    #[test]
    fn pods() {
        let c = from_yaml("routes: [{ path: /a }]").unwrap();
        assert_eq!((c.pods.count, c.pods.balancer), (1, Balancer::RoundRobin), "one pod by default");
        assert_eq!(c.abandoned_requests, Abandoned::Cancel, "cancel by default");
        assert_eq!(from_yaml("abandoned_requests: finish").unwrap().abandoned_requests, Abandoned::Finish);
        assert!(err("abandoned_requests: later").contains("unknown variant"));
        let c = from_yaml("pods: { count: 3, balancer: least_connections, overrides: [{ pod: 2, capacity: { max_concurrency: 1 } }] }").unwrap();
        assert_eq!(c.pods.capacity(2, &c.capacity).max_concurrency, 1);
        assert_eq!(c.pods.capacity(0, &c.capacity).max_concurrency, 100);
        for (yaml, expected) in [
            ("pods: { count: 0 }", "pods.count must be 1 to"),
            ("pods: { count: 5000 }", "pods.count must be 1 to"),
            ("pods: { count: 2, overrides: [{ pod: 2 }] }", "pod 2 does not exist; pods are numbered 0 to 1"),
            ("pods: { count: 2, overrides: [{ pod: 1 }, { pod: 1 }] }", "listed twice"),
            (
                "pods: { count: 2, overrides: [{ pod: 1, latency: { dist: fixed, ms: -1 } }] }",
                "pods.overrides[0] (pod 1): invalid latency",
            ),
            (
                "pods: { count: 2, overrides: [{ pod: 1, errors: { error_rate: 2 } }] }",
                "pods.overrides[0] (pod 1): error_rate",
            ),
            (
                "pods: { count: 2, overrides: [{ pod: 1, network: { reset_rate: 2 } }] }",
                "pods.overrides[0] (pod 1): reset_rate",
            ),
            ("pods: { count: 2, overrides: [{ pod: 1, capacity: { reject_status: 7 } }] }", "capacity.reject_status"),
            ("pods: { balancer: weighted }", "unknown variant"),
            ("pods: { count: 2, overrides: [{ pod: 1, slow: true }] }", "unknown field"),
        ] {
            let e = err(yaml);
            assert!(e.contains(expected), "{yaml}\n  expected '{expected}' in: {e}");
        }
    }
}
