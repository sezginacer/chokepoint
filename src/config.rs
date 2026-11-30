use crate::matching::{self, Condition};
use crate::sim::RouteState;
use crate::template::{Ctx, Escape, Template};
use axum::http::{HeaderName, HeaderValue};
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
            routes: vec![],
            timeline: Timeline::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Timeline {
    /// Start when chokepoint starts. If false, start with POST /__admin/timeline/start.
    pub autostart: bool,
    pub steps: Vec<TimelineStep>,
}

impl Default for Timeline {
    fn default() -> Self {
        Self { autostart: true, steps: vec![] }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimelineStep {
    /// Time since the timeline started: `90s`, `1500ms`, `2m`, `1h`, or a number of seconds.
    pub at: Dur,
    /// Changes to apply, like a PATCH to /__admin/config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<serde_json::Value>,
    /// Go back to the config the timeline started with.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reset: bool,
}

/// A duration written as `90s`, `1500ms`, `2m`, `1h` or a number of seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "DurRepr", into = "String")]
pub struct Dur(pub std::time::Duration);

#[derive(Deserialize)]
#[serde(untagged)]
enum DurRepr {
    Seconds(f64),
    Text(String),
}

impl TryFrom<DurRepr> for Dur {
    type Error = String;
    fn try_from(r: DurRepr) -> Result<Self, String> {
        let secs = match r {
            DurRepr::Seconds(s) => s,
            DurRepr::Text(t) => {
                let t = t.trim();
                let split = t.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(t.len());
                let (num, unit) = t.split_at(split);
                let n: f64 = num.trim().parse().map_err(|_| format!("bad duration '{t}'"))?;
                let scale = match unit {
                    "ms" => 0.001,
                    "s" | "" => 1.0,
                    "m" => 60.0,
                    "h" => 3600.0,
                    _ => return Err(format!("bad duration unit in '{t}'; use ms, s, m or h")),
                };
                n * scale
            }
        };
        if !secs.is_finite() || !(0.0..=7.0 * 86_400.0).contains(&secs) {
            return Err(format!("duration must be between 0 and 7 days, got {secs}s"));
        }
        Ok(Dur(std::time::Duration::from_millis((secs * 1000.0).round() as u64)))
    }
}

impl From<Dur> for String {
    fn from(d: Dur) -> String {
        d.to_string()
    }
}

impl std::fmt::Display for Dur {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let ms = self.0.as_millis();
        if ms % 1000 == 0 { write!(f, "{}s", ms / 1000) } else { write!(f, "{ms}ms") }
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
    /// None or "*" = any method.
    pub method: Option<String>,
    /// Segments: literal, `:name` (captured, usable as {{name}}), or a final `*`.
    pub path: String,
    pub status: u16,
    pub content_type: String,
    /// Header values are templates too (rendered without escaping; unsafe results are dropped).
    pub headers: HashMap<String, String>,
    /// A template, see `template.rs`: {{path.id}}, {{query.page}}, {{header.x-tenant}},
    /// {{body.order.items[0].sku | json}}, {{body}}, {{method}}, {{now_ms}}, {{uuid}} ...
    pub body: String,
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
    /// Identifies a route across config changes: method and path, e.g. `POST /v1/payments`.
    pub fn key(&self) -> String {
        format!("{} {}", self.method.as_deref().unwrap_or("*").to_ascii_uppercase(), self.path)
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
    pub latency: Option<Latency>,
}

/// A response ready to render.
#[derive(Debug)]
pub struct CompiledResponse {
    pub status: u16,
    pub content_type: String,
    pub escape: Escape,
    pub body: Template,
    pub headers: Vec<(HeaderName, Template)>,
    pub echo_headers: Vec<HeaderName>,
    pub latency: Option<Latency>,
}

#[derive(Debug)]
pub struct CompiledRoute {
    pub default: CompiledResponse,
    pub conditional: Vec<(Vec<Condition>, CompiledResponse)>,
    pub weighted: Vec<(f64, CompiledResponse)>,
}

impl CompiledRoute {
    /// Picks the response for this request.
    pub fn select(&self, ctx: &Ctx) -> &CompiledResponse {
        if let Some((_, r)) = self.conditional.iter().find(|(conds, _)| matching::all_match(conds, ctx)) {
            return r;
        }
        if !self.weighted.is_empty() {
            let total: f64 = self.weighted.iter().map(|(w, _)| w).sum();
            let mut roll = rand::random::<f64>() * total;
            for (w, r) in &self.weighted {
                if roll < *w {
                    return r;
                }
                roll -= w;
            }
            return &self.weighted[self.weighted.len() - 1].1;
        }
        &self.default
    }
}

/// The raw parts of one response, before compiling.
struct ResponseSpec<'a> {
    status: u16,
    content_type: &'a str,
    headers: &'a HashMap<String, String>,
    body: &'a str,
    latency: Option<&'a Latency>,
}

/// Compiles one response; `what` names it in error messages.
fn compile_response(
    what: &str,
    params: &[&str],
    echo_headers: &[HeaderName],
    spec: ResponseSpec,
) -> Result<CompiledResponse, String> {
    let ResponseSpec { status, content_type, headers, body, latency } = spec;
    check_status(&format!("{what} status"), status)?;
    if let Some(l) = latency {
        check_latency(l)?;
    }
    let body_t = Template::compile(body, params).map_err(|e| format!("{what} body: {e}"))?;
    let mut compiled_headers = Vec::new();
    let mut names: Vec<_> = headers.keys().collect();
    names.sort(); // stable order
    for k in names {
        let v = &headers[k];
        let name = HeaderName::from_bytes(k.as_bytes()).map_err(|_| format!("bad header name: {k}"))?;
        let t = Template::compile(v, params).map_err(|e| format!("{what} header {k}: {e}"))?;
        if t.is_static() {
            HeaderValue::from_str(v).map_err(|_| format!("bad header value for {k}"))?;
        }
        compiled_headers.push((name, t));
    }
    let escape = if content_type.to_ascii_lowercase().contains("json") { Escape::Json } else { Escape::None };
    HeaderValue::from_str(content_type).map_err(|_| format!("{what}: bad content_type"))?;
    Ok(CompiledResponse {
        status,
        content_type: content_type.to_string(),
        escape,
        body: body_t,
        headers: compiled_headers,
        echo_headers: echo_headers.to_vec(),
        latency: latency.cloned(),
    })
}

impl Default for Route {
    fn default() -> Self {
        Self {
            method: None,
            path: "/*".into(),
            status: 200,
            content_type: "application/json".into(),
            headers: HashMap::new(),
            body: "{}".into(),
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

fn check_status(name: &str, v: u16) -> Result<(), String> {
    if (100..=999).contains(&v) { Ok(()) } else { Err(format!("{name} is not a valid HTTP status: {v}")) }
}

fn check_latency(l: &Latency) -> Result<(), String> {
    match *l {
        Latency::None => Ok(()),
        Latency::Fixed { ms } if ms >= 0.0 => Ok(()),
        Latency::Uniform { min_ms, max_ms } if min_ms >= 0.0 && max_ms >= min_ms => Ok(()),
        Latency::Normal { mean_ms, stddev_ms } if mean_ms >= 0.0 && stddev_ms >= 0.0 => Ok(()),
        Latency::Lognormal { median_ms, p99_ms } if median_ms > 0.0 && p99_ms >= median_ms => Ok(()),
        _ => Err(format!("invalid latency settings: {l:?}")),
    }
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

impl Config {
    /// Checks values and sorts the load curve. Call before using a new config.
    pub fn validate(mut self) -> Result<Self, String> {
        check_status("capacity.reject_status", self.capacity.reject_status)?;
        check_status("rate_limit.status", self.rate_limit.status)?;
        if self.rate_limit.rps < 0.0 || self.rate_limit.burst < 0.0 {
            return Err("rate_limit values must not be negative".into());
        }
        check_latency(&self.latency)?;
        check_errors(&self.errors)?;
        check_network(&self.network)?;
        for r in &mut self.routes {
            if !r.path.starts_with('/') {
                return Err(format!("route path must start with '/': {}", r.path));
            }
            if let Some(c) = &r.capacity {
                check_status("route capacity.reject_status", c.reject_status)?;
            }
            if let Some(rl) = &r.rate_limit {
                check_status("route rate_limit.status", rl.status)?;
                if rl.rps < 0.0 || rl.burst < 0.0 {
                    return Err(format!("route {} rate_limit values must not be negative", r.path));
                }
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
            let params: Vec<&str> = r.path.split('/').filter_map(|s| s.strip_prefix(':')).collect();
            let echo: Vec<HeaderName> = r
                .echo_headers
                .iter()
                .map(|h| HeaderName::from_bytes(h.as_bytes()).map_err(|_| format!("bad echo_headers name: {h}")))
                .collect::<Result<_, _>>()?;
            let what = format!("route {}", r.path);
            let spec = ResponseSpec {
                status: r.status,
                content_type: &r.content_type,
                headers: &r.headers,
                body: &r.body,
                latency: None,
            };
            let default = compile_response(&what, &params, &echo, spec)?;
            let (mut conditional, mut weighted) = (Vec::new(), Vec::new());
            for (i, v) in r.responses.iter().enumerate() {
                let what = format!("route {} responses[{i}]", r.path);
                let mut headers = r.headers.clone();
                headers.extend(v.headers.clone());
                let spec = ResponseSpec {
                    status: v.status.unwrap_or(r.status),
                    content_type: v.content_type.as_deref().unwrap_or(&r.content_type),
                    headers: &headers,
                    body: v.body.as_deref().unwrap_or(&r.body),
                    latency: v.latency.as_ref(),
                };
                let compiled = compile_response(&what, &params, &echo, spec)?;
                match (&v.when, v.weight) {
                    (Some(when), None) => conditional
                        .push((matching::compile(when, &params).map_err(|e| format!("{what}: {e}"))?, compiled)),
                    (None, Some(w)) if w > 0.0 && w.is_finite() => weighted.push((w, compiled)),
                    (None, Some(w)) => return Err(format!("{what}: weight must be a positive number, got {w}")),
                    (Some(_), Some(_)) => return Err(format!("{what}: use either 'when' or 'weight', not both")),
                    (None, None) => return Err(format!("{what}: needs 'when' or 'weight'")),
                }
            }
            r.compiled = Some(Arc::new(CompiledRoute { default, conditional, weighted }));
        }
        self.load_curve.sort_by_key(|s| s.above_inflight);
        self.check_timeline()?;
        Ok(self)
    }

    /// Checks each step's shape, then plays the timeline on a copy of this config so a
    /// step that would produce an invalid config is caught now, not mid-test.
    fn check_timeline(&mut self) -> Result<(), String> {
        if self.timeline.steps.is_empty() {
            return Ok(());
        }
        self.timeline.steps.sort_by_key(|s| s.at);
        let mut base = serde_json::to_value(&*self).map_err(|e| e.to_string())?;
        if let Some(o) = base.as_object_mut() {
            o.remove("timeline");
        }
        let mut current = base.clone();
        for (i, step) in self.timeline.steps.iter().enumerate() {
            let what = format!("timeline step {} (at {})", i + 1, step.at);
            match (&step.patch, step.reset) {
                (Some(_), true) => return Err(format!("{what}: use either 'patch' or 'reset', not both")),
                (None, false) => return Err(format!("{what}: needs 'patch' or 'reset: true'")),
                (None, true) => current = base.clone(),
                (Some(p), false) => {
                    let Some(obj) = p.as_object() else {
                        return Err(format!("{what}: patch must be an object"));
                    };
                    if let Some(k) = ["timeline", "listen"].iter().find(|k| obj.contains_key(**k)) {
                        return Err(format!("{what}: a step cannot change '{k}'"));
                    }
                    merge(&mut current, p.clone());
                }
            }
            serde_json::from_value::<Config>(current.clone())
                .map_err(|e| e.to_string())
                .and_then(Config::validate)
                .map_err(|e| format!("{what}: {e}"))?;
        }
        Ok(())
    }

    /// This config with `patch` merged in (JSON merge patch), validated.
    pub fn patched(&self, patch: serde_json::Value) -> Result<Config, String> {
        let mut v = serde_json::to_value(self).map_err(|e| e.to_string())?;
        merge(&mut v, patch);
        serde_json::from_value::<Config>(v).map_err(|e| e.to_string()).and_then(Config::validate)
    }
}

impl Config {
    /// Gives each route the live state of the same route (same `key`) in `old`, so that
    /// in-flight counts, queues and rate-limit tokens survive a config change. New
    /// limits take effect at once, also for requests already waiting.
    pub fn carry_over_route_state(&mut self, old: &Config) {
        for r in &mut self.routes {
            let key = r.key();
            if let Some(o) = old.routes.iter().find(|o| o.key() == key) {
                r.state = o.state.clone();
            }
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

    fn from_yaml(y: &str) -> Result<Config, String> {
        serde_yaml::from_str::<Config>(y).map_err(|e| e.to_string()).and_then(Config::validate)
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
            ("routes: [{ path: /a, capacity: { reject_status: 7 } }]", "route capacity.reject_status"),
            ("routes: [{ path: /a, rate_limit: { status: 7 } }]", "route rate_limit.status"),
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
    fn durations() {
        let d = |y: &str| serde_yaml::from_str::<Dur>(y).map(|d| d.0.as_millis());
        assert_eq!(d("90s").unwrap(), 90_000);
        assert_eq!(d("1500ms").unwrap(), 1500);
        assert_eq!(d("2m").unwrap(), 120_000);
        assert_eq!(d("1h").unwrap(), 3_600_000);
        assert_eq!(d("2.5").unwrap(), 2500);
        assert_eq!(d("'7'").unwrap(), 7000);
        for bad in ["abc", "5d", "-1", "9999999", "1x"] {
            assert!(d(bad).is_err(), "{bad}");
        }
        assert_eq!(String::from(Dur(std::time::Duration::from_millis(1500))), "1500ms");
        assert_eq!(String::from(Dur(std::time::Duration::from_secs(60))), "60s");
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
}
