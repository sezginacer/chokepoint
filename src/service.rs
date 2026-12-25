//! The simulated service: route matching, limits, latency, faults and the response.

use crate::AppState;
use crate::config::{Abandoned, LogFormat, Route};
use crate::metrics::{Metrics, NetFault, Outcome};
use crate::response::CompiledResponse;
use crate::sim::GateError;
use crate::{network, sim, template};
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

pub async fn handle(
    State(st): State<Arc<AppState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Counts the request's outcome once, and writes its log line when it ends. A request
    // dropped before an outcome (the client went away) is counted as `client_gone`.
    let cfg = st.cfg.load();
    let log = cfg.log_requests.then(|| LogLine::new(&method, &uri, cfg.log_format));
    drop(cfg);
    let tally = Tally::new(&st.metrics, log);
    let resp = serve(&st, &method, &uri, &headers, &body, &tally).await;
    // A reset sends no status line at all.
    tally.note(|l| l.status = (l.fault != Some(NetFault::Reset.name())).then(|| resp.status().as_u16()));
    resp
}

async fn serve(
    st: &Arc<AppState>,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: &Bytes,
    tally: &Tally<'_>,
) -> Response {
    let arrived = Instant::now();
    let cfg = st.cfg.load_full();
    let m = &st.metrics;

    // Parsed at most once, and only if a route's `when` or the response looks at the body.
    let ctx = template::Ctx::new(method.as_str(), uri.path(), uri.query(), &[], headers, body);
    let Some((route, params)) = match_route(&cfg.routes, &ctx) else {
        tally.count(Outcome::NotFound);
        let msg = if find_route(&cfg.routes, &ctx, false).is_some() {
            "no route matched this request: a route has this method and path, but its `when` does not hold"
        } else {
            "no route configured for this method and path"
        };
        return error(StatusCode::NOT_FOUND, msg);
    };

    tally.note(|l| l.route = Some(route.key()));
    let _ = tally.route.set(route.state.clone());

    // Route limits first, then the service-wide ones: a route's own pool sits inside the service.
    let rs = route.state.clone();
    if let Some(rl) = &route.rate_limit {
        if !rs.bucket.try_take(rl) {
            tally.count(Outcome::RejectedRouteRateLimit);
            return rate_limited(rl.status, "route rate limit exceeded");
        }
    }
    if !st.bucket.try_take(&cfg.rate_limit) {
        tally.count(Outcome::RejectedRateLimit);
        return rate_limited(cfg.rate_limit.status, "rate limit exceeded");
    }

    let route_permit = match &route.capacity {
        None => None,
        Some(cap) => match rs.gate.acquire(cap, || rs.max_concurrency.load(SeqCst)).await {
            Ok((p, _)) => Some(p),
            Err(e) => return reject(tally, Scope::Route, e, cap.reject_status),
        },
    };
    // The load balancer picks a pod; the request then waits in that pod's queue.
    let pods = st.pods.load_full();
    let pod_index = sim::pick_pod(cfg.pods.balancer, &pods, &st.next_pod);
    let pod = &pods[pod_index];
    pod.requests.fetch_add(1, SeqCst);
    tally.note(|l| l.pod = (pods.len() > 1).then_some(pod_index));
    let pod_override = cfg.pods.override_for(pod_index);
    let pod_capacity = cfg.pods.capacity(pod_index, &cfg.capacity);
    let live_max = || {
        let c = st.cfg.load();
        c.pods.capacity(pod_index, &c.capacity).max_concurrency
    };
    let (pod_permit, in_flight) = match pod.gate.acquire(pod_capacity, live_max).await {
        Ok(p) => p,
        Err(e) => return reject(tally, Scope::Service, e, pod_capacity.reject_status),
    };
    let waited = arrived.elapsed();
    m.queue_wait.observe(waited);
    rs.stats.queue_wait.observe(waited);
    tally.note(|l| l.queue_ms = Some(waited.as_secs_f64() * 1000.0));

    let Some(compiled) = &route.compiled else {
        tally.forget();
        return error(StatusCode::INTERNAL_SERVER_ERROR, "route was not compiled");
    };
    // Pick the response now: a variant may have its own latency.
    let ctx = ctx.with_params(&params);
    if let Some(seed) = request_seed(&cfg, route, compiled, &ctx, &st.seeded_requests) {
        ctx.reseed(seed);
    }
    let chosen = compiled.select(&ctx);
    route.state.stats.chose(chosen.index);
    tally.note(|l| l.response = Some(chosen.label.clone()));

    // A pod override wins: a sick pod is slow or faulty for every route it serves.
    let errors = pod_override.and_then(|o| o.errors.as_ref()).or(route.errors.as_ref()).unwrap_or(&cfg.errors);
    let latency = pod_override
        .and_then(|o| o.latency.as_ref())
        .or(chosen.latency.as_ref())
        .or(route.latency.as_ref())
        .unwrap_or(&cfg.latency);
    let net = pod_override.and_then(|o| o.network.as_ref()).or(route.network.as_ref()).unwrap_or(&cfg.network);
    // Drawn in a fixed order, so a seeded request always gets the same ones.
    let (sampled_ms, roll, net_roll) = ctx.with_rng(|r| {
        use rand::RngExt;
        (sim::sample_ms(latency, r), r.random::<f64>(), r.random::<f64>())
    });
    let delay_ms = sampled_ms + sim::load_extra_ms(&cfg.load_curve, in_flight);

    // A hung request keeps its slot for hang_ms instead of the latency, like a stuck worker.
    let hang = roll < errors.hang_rate;
    let wait = if hang { Duration::from_millis(errors.hang_ms) } else { Duration::from_secs_f64(delay_ms / 1000.0) };
    let slots = (route_permit, pod_permit);
    let _slots = if wait.is_zero() {
        // No timer: registering one costs a lock in tokio's timer, for nothing.
        Some(slots)
    } else if cfg.abandoned_requests == Abandoned::Finish {
        // The work runs in its own task that owns the slots: if the client goes away and
        // this handler is dropped, the task still runs to the end and only then frees them.
        let work = tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            drop(slots);
        });
        let _ = work.await;
        None
    } else {
        tokio::time::sleep(wait).await;
        Some(slots)
    };
    if hang {
        tally.count(Outcome::HangInjected);
        return error(StatusCode::GATEWAY_TIMEOUT, "injected hang");
    }

    let resp = if roll < errors.hang_rate + errors.error_rate {
        tally.count(Outcome::ErrorInjected);
        raw_json(status(errors.error_status), &errors.error_body)
    } else {
        tally.count(Outcome::Ok);
        build_response(chosen, &ctx)
    };
    m.latency.observe(arrived.elapsed());
    rs.stats.latency.observe(arrived.elapsed());
    let (resp, fault) = network::shape(resp, net, m, net_roll).await;
    tally.note(|l| l.fault = fault.map(NetFault::name));
    resp
}

/// The seed for this request's random draws: from its route's `random_key`, so the same key
/// always gets the same variant, latency, faults and generated values; else from `seed` and
/// the request's number, so a run sent one request at a time repeats; else none.
fn request_seed(
    cfg: &crate::config::Config,
    route: &Route,
    compiled: &crate::response::CompiledRoute,
    ctx: &template::Ctx,
    counter: &std::sync::atomic::AtomicU64,
) -> Option<u64> {
    if let Some(k) = &compiled.random_key {
        let key = k.render(ctx, template::Escape::None);
        return Some(fnv1a(&[&cfg.seed.unwrap_or(0).to_le_bytes(), route.key().as_bytes(), key.as_bytes()]));
    }
    cfg.seed.map(|s| fnv1a(&[&s.to_le_bytes(), &counter.fetch_add(1, SeqCst).to_le_bytes()]))
}

/// FNV-1a over the parts, with a separator: stable across builds, unlike `DefaultHasher`.
fn fnv1a(parts: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in parts.iter().flat_map(|p| p.iter().chain(&[0xff])) {
        h = (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// The first route whose method, path and `when` fit the request, with its path parameters.
pub fn match_route<'a>(routes: &'a [Route], ctx: &template::Ctx) -> Option<(&'a Route, Vec<(String, String)>)> {
    find_route(routes, ctx, true)
}

/// `match_route`, optionally ignoring `when`: to explain a 404.
fn find_route<'a>(
    routes: &'a [Route],
    ctx: &template::Ctx,
    check_when: bool,
) -> Option<(&'a Route, Vec<(String, String)>)> {
    let fits = |r: &Route| !check_when || r.compiled.as_ref().is_none_or(|c| crate::matching::all_match(&c.when, ctx));
    let segs: Vec<&str> = ctx.path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    'routes: for r in routes {
        if let Some(m) = &r.method {
            if m != "*" && !m.eq_ignore_ascii_case(ctx.method) {
                continue;
            }
        }
        let pat: Vec<&str> = r.path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
        let mut params = Vec::new();
        for (i, p) in pat.iter().enumerate() {
            if *p == "*" && i == pat.len() - 1 {
                if fits(r) {
                    return Some((r, params));
                }
                continue 'routes;
            }
            let Some(s) = segs.get(i) else { continue 'routes };
            if let Some(name) = p.strip_prefix(':') {
                let value = percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned();
                params.push((name.to_string(), value));
            } else if p != s {
                continue 'routes;
            }
        }
        if pat.len() == segs.len() && fits(r) {
            return Some((r, params));
        }
    }
    None
}

fn build_response(resp: &CompiledResponse, ctx: &template::Ctx) -> Response {
    let mut b = Response::builder().status(status(resp.status)).header(header::CONTENT_TYPE, &resp.content_type);
    for name in &resp.echo_headers {
        if let Some(v) = ctx.headers.get(name) {
            b = b.header(name, v);
        }
    }
    for (name, t) in &resp.headers {
        // A value with control characters (e.g. CR/LF from the request) is invalid and skipped,
        // so request data can never add headers of its own.
        if let Ok(v) = HeaderValue::from_str(&t.render(ctx, template::Escape::None)) {
            b = b.header(name, v);
        }
    }
    b.body(Body::from(resp.body.render(ctx, resp.escape)))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn status(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn rate_limited(code: u16, msg: &str) -> Response {
    let mut r = error(status(code), msg);
    r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    r
}

#[derive(Clone, Copy)]
enum Scope {
    Route,
    Service,
}

/// The response when a request gets no slot, counted under the right outcome.
fn reject(tally: &Tally, scope: Scope, e: GateError, code: u16) -> Response {
    let (outcome, msg) = match (scope, e) {
        (Scope::Route, GateError::QueueFull) => (Outcome::RejectedRouteQueueFull, "route over capacity: queue full"),
        (Scope::Route, GateError::QueueTimeout) => {
            (Outcome::RejectedRouteQueueTimeout, "route over capacity: queue timeout")
        }
        (Scope::Service, GateError::QueueFull) => (Outcome::RejectedQueueFull, "over capacity: queue full"),
        (Scope::Service, GateError::QueueTimeout) => (Outcome::RejectedQueueTimeout, "over capacity: queue timeout"),
    };
    tally.count(outcome);
    error(status(code), msg)
}

/// Counts one outcome per request, and writes the request's log line when it ends. If
/// the request is dropped before an outcome was counted, the client went away: it is
/// counted (and logged) as `client_gone`.
struct Tally<'a> {
    metrics: &'a Metrics,
    /// The matched route, whose own counters also get the outcome.
    route: std::sync::OnceLock<Arc<sim::RouteState>>,
    counted: AtomicBool,
    log: Option<Mutex<LogLine>>,
}

impl<'a> Tally<'a> {
    fn new(metrics: &'a Metrics, log: Option<LogLine>) -> Self {
        Self { metrics, route: Default::default(), counted: AtomicBool::new(false), log: log.map(Mutex::new) }
    }

    fn count(&self, o: Outcome) {
        if !self.counted.swap(true, SeqCst) {
            self.metrics.count(o);
            if let Some(r) = self.route.get() {
                r.stats.count(o);
            }
            self.note(|l| l.outcome = o.name());
        }
    }

    /// Ends the request without an outcome.
    fn forget(&self) {
        self.counted.store(true, SeqCst);
    }

    /// Records a detail for the log line; does nothing when logging is off.
    fn note(&self, f: impl FnOnce(&mut LogLine)) {
        if let Some(l) = &self.log {
            f(&mut l.lock().unwrap());
        }
    }
}

impl Drop for Tally<'_> {
    fn drop(&mut self) {
        self.count(Outcome::ClientGone);
        if let Some(l) = &self.log {
            println!("{}", l.lock().unwrap().format());
        }
    }
}

/// What the request log says about one request.
pub struct LogLine {
    at_ms: i64,
    started: Instant,
    method: String,
    target: String,
    route: Option<String>,
    pod: Option<usize>,
    response: Option<String>,
    outcome: &'static str,
    status: Option<u16>,
    queue_ms: Option<f64>,
    fault: Option<&'static str>,
    style: LogFormat,
}

impl LogLine {
    fn new(method: &Method, uri: &Uri, style: LogFormat) -> Self {
        let at_ms =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        Self {
            at_ms,
            started: Instant::now(),
            method: method.to_string(),
            target: uri.path_and_query().map_or_else(|| uri.path().to_string(), |p| p.to_string()),
            route: None,
            pod: None,
            response: None,
            outcome: "-",
            status: None,
            queue_ms: None,
            fault: None,
            style,
        }
    }

    /// One line, `key=value` after the method and target; `-` for what does not apply.
    fn format(&self) -> String {
        let dash = |v: Option<String>| v.unwrap_or_else(|| "-".into());
        let total_ms = self.started.elapsed().as_secs_f64() * 1000.0;
        if self.style == LogFormat::Json {
            let round = |ms: f64| (ms * 10.0).round() / 10.0;
            return serde_json::json!({
                "time": crate::generators::iso_utc(self.at_ms),
                "method": self.method,
                "target": self.target,
                "route": self.route,
                "pod": self.pod,
                "response": self.response,
                "outcome": self.outcome,
                "status": self.status,
                "queue_ms": self.queue_ms.map(round),
                "total_ms": round(total_ms),
                "fault": self.fault,
            })
            .to_string();
        }
        format!(
            "{} {} {} route={} pod={} response={} outcome={} status={} queue_ms={} total_ms={:.1} fault={}",
            crate::generators::iso_utc(self.at_ms),
            self.method,
            self.target,
            dash(self.route.as_ref().map(|r| format!("{r:?}"))),
            dash(self.pod.map(|p| p.to_string())),
            dash(self.response.clone()),
            self.outcome,
            dash(self.status.map(|s| s.to_string())),
            dash(self.queue_ms.map(|q| format!("{q:.1}"))),
            total_ms,
            self.fault.unwrap_or("-"),
        )
    }
}

/// `{"error": msg}` with this status. Every error chokepoint itself writes goes through here.
pub fn error(code: StatusCode, msg: &str) -> Response {
    (code, axum::Json(serde_json::json!({ "error": msg }))).into_response()
}

/// A JSON body given as text, e.g. a configured `error_body`.
fn raw_json(code: StatusCode, body: &str) -> Response {
    (code, [(header::CONTENT_TYPE, "application/json")], body.to_string()).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_line_format() {
        let uri: Uri = "/v1/orders/42?expand=items".parse().unwrap();
        let mut l = LogLine::new(&Method::POST, &uri, LogFormat::Text);
        l.at_ms = 0;
        let empty = l.format();
        assert!(
            empty.starts_with(
                "1970-01-01T00:00:00.000Z POST /v1/orders/42?expand=items route=- pod=- response=- outcome=- status=- queue_ms=- total_ms="
            ),
            "{empty}"
        );
        assert!(empty.ends_with(" fault=-"), "{empty}");

        l.route = Some("POST /v1/orders/:id".into());
        l.pod = Some(1);
        l.response = Some("responses[0]".into());
        l.outcome = Outcome::Ok.name();
        l.status = Some(402);
        l.queue_ms = Some(3.04);
        l.fault = Some("truncated");
        let full = l.format();
        assert!(
            full.contains(r#"route="POST /v1/orders/:id" pod=1 response=responses[0] outcome=ok status=402 queue_ms=3.0 total_ms="#),
            "{full}"
        );
        assert!(full.ends_with(" fault=truncated"), "{full}");

        l.style = LogFormat::Json;
        let mut v: serde_json::Value = serde_json::from_str(&l.format()).unwrap();
        assert!(v["total_ms"].as_f64().unwrap() >= 0.0);
        v.as_object_mut().unwrap().remove("total_ms");
        assert_eq!(
            v,
            serde_json::json!({
                "time": "1970-01-01T00:00:00.000Z", "method": "POST", "target": "/v1/orders/42?expand=items",
                "route": "POST /v1/orders/:id", "pod": 1, "response": "responses[0]", "outcome": "ok",
                "status": 402, "queue_ms": 3.0, "fault": "truncated",
            })
        );
    }
}
