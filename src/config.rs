use crate::template::{Escape, Template};
use axum::http::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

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
    pub routes: Vec<Route>,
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
            routes: vec![],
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
    /// Built by `Config::validate`.
    #[serde(skip)]
    pub compiled: Option<Arc<CompiledRoute>>,
}

#[derive(Debug)]
pub struct CompiledRoute {
    pub body: Template,
    pub escape: Escape,
    pub headers: Vec<(HeaderName, Template)>,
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
            compiled: None,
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
        for r in &mut self.routes {
            if !r.path.starts_with('/') {
                return Err(format!("route path must start with '/': {}", r.path));
            }
            check_status("route status", r.status)?;
            if let Some(l) = &r.latency {
                check_latency(l)?;
            }
            if let Some(e) = &r.errors {
                check_errors(e)?;
            }
            let params: Vec<&str> = r.path.split('/').filter_map(|s| s.strip_prefix(':')).collect();
            let body = Template::compile(&r.body, &params).map_err(|e| format!("route {} body: {e}", r.path))?;
            let mut headers = Vec::new();
            for (k, v) in &r.headers {
                let name = HeaderName::from_bytes(k.as_bytes()).map_err(|_| format!("bad header name: {k}"))?;
                let t = Template::compile(v, &params).map_err(|e| format!("route {} header {k}: {e}", r.path))?;
                if t.is_static() {
                    HeaderValue::from_str(v).map_err(|_| format!("bad header value for {k}"))?;
                }
                headers.push((name, t));
            }
            let escape = if r.content_type.to_ascii_lowercase().contains("json") { Escape::Json } else { Escape::None };
            r.compiled = Some(Arc::new(CompiledRoute { body, escape, headers }));
        }
        self.load_curve.sort_by_key(|s| s.above_inflight);
        Ok(self)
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
