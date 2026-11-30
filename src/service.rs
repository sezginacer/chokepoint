//! The simulated service: route matching, limits, latency, faults and the response.

use crate::AppState;
use crate::config::Route;
use crate::metrics::{Metrics, Outcome};
use crate::response::CompiledResponse;
use crate::sim::GateError;
use crate::{network, sim, template};
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;
use tokio::time::Instant;

pub async fn handle(
    State(st): State<Arc<AppState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let arrived = Instant::now();
    let cfg = st.cfg.load_full();
    let m = &st.metrics;

    let Some((route, params)) = match_route(&cfg.routes, &method, uri.path()) else {
        m.count(Outcome::NotFound);
        return error(StatusCode::NOT_FOUND, "no route configured for this path");
    };

    // Route limits first, then the service-wide ones: a route's own pool sits inside the service.
    let rs = route.state.clone();
    if let Some(rl) = &route.rate_limit {
        if !rs.bucket.try_take(rl) {
            m.count(Outcome::RejectedRouteRateLimit);
            return rate_limited(rl.status, "route rate limit exceeded");
        }
    }
    if !st.bucket.try_take(&cfg.rate_limit) {
        m.count(Outcome::RejectedRateLimit);
        return rate_limited(cfg.rate_limit.status, "rate limit exceeded");
    }

    let _route_permit = match &route.capacity {
        None => None,
        Some(cap) => match rs.gate.acquire(cap, || rs.max_concurrency.load(SeqCst)).await {
            Ok((p, _)) => Some(p),
            Err(e) => return reject(m, Scope::Route, e, cap.reject_status),
        },
    };
    // The load balancer picks a pod; the request then waits in that pod's queue.
    let pods = st.pods.load_full();
    let pod_index = sim::pick_pod(cfg.pods.balancer, &pods, &st.next_pod);
    let pod = &pods[pod_index];
    pod.requests.fetch_add(1, SeqCst);
    let pod_override = cfg.pods.override_for(pod_index);
    let pod_capacity = cfg.pods.capacity(pod_index, &cfg.capacity);
    let live_max = || {
        let c = st.cfg.load();
        c.pods.capacity(pod_index, &c.capacity).max_concurrency
    };
    let (_permit, in_flight) = match pod.gate.acquire(pod_capacity, live_max).await {
        Ok(p) => p,
        Err(e) => return reject(m, Scope::Service, e, pod_capacity.reject_status),
    };
    m.queue_wait.observe(arrived.elapsed());

    let Some(compiled) = &route.compiled else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "route was not compiled");
    };
    // Pick the response now: a variant may have its own latency.
    let ctx = template::Ctx::new(method.as_str(), uri.path(), uri.query(), &params, &headers, &body);
    let chosen = compiled.select(&ctx);

    // A pod override wins: a sick pod is slow or faulty for every route it serves.
    let errors = pod_override.and_then(|o| o.errors.as_ref()).or(route.errors.as_ref()).unwrap_or(&cfg.errors);
    let latency = pod_override
        .and_then(|o| o.latency.as_ref())
        .or(chosen.latency.as_ref())
        .or(route.latency.as_ref())
        .unwrap_or(&cfg.latency);
    let net = pod_override.and_then(|o| o.network.as_ref()).or(route.network.as_ref()).unwrap_or(&cfg.network);
    let delay_ms = sim::sample_ms(latency) + sim::load_extra_ms(&cfg.load_curve, in_flight);
    let roll: f64 = rand::random();

    // A hung request keeps its slot, like a stuck worker in a real service.
    if roll < errors.hang_rate {
        m.count(Outcome::HangInjected);
        tokio::time::sleep(Duration::from_millis(errors.hang_ms)).await;
        return error(StatusCode::GATEWAY_TIMEOUT, "injected hang");
    }

    tokio::time::sleep(Duration::from_secs_f64(delay_ms / 1000.0)).await;

    let resp = if roll < errors.hang_rate + errors.error_rate {
        m.count(Outcome::ErrorInjected);
        raw_json(status(errors.error_status), &errors.error_body)
    } else {
        m.count(Outcome::Ok);
        build_response(chosen, &ctx)
    };
    m.latency.observe(arrived.elapsed());
    network::shape(resp, net, m).await
}

pub fn match_route<'a>(routes: &'a [Route], method: &Method, path: &str) -> Option<(&'a Route, Vec<(String, String)>)> {
    let segs: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    'routes: for r in routes {
        if let Some(m) = &r.method {
            if m != "*" && !m.eq_ignore_ascii_case(method.as_str()) {
                continue;
            }
        }
        let pat: Vec<&str> = r.path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
        let mut params = Vec::new();
        for (i, p) in pat.iter().enumerate() {
            if *p == "*" && i == pat.len() - 1 {
                return Some((r, params));
            }
            let Some(s) = segs.get(i) else { continue 'routes };
            if let Some(name) = p.strip_prefix(':') {
                let value = percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned();
                params.push((name.to_string(), value));
            } else if p != s {
                continue 'routes;
            }
        }
        if pat.len() == segs.len() {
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
fn reject(m: &Metrics, scope: Scope, e: GateError, code: u16) -> Response {
    let (outcome, msg) = match (scope, e) {
        (Scope::Route, GateError::QueueFull) => (Outcome::RejectedRouteQueueFull, "route over capacity: queue full"),
        (Scope::Route, GateError::QueueTimeout) => {
            (Outcome::RejectedRouteQueueTimeout, "route over capacity: queue timeout")
        }
        (Scope::Service, GateError::QueueFull) => (Outcome::RejectedQueueFull, "over capacity: queue full"),
        (Scope::Service, GateError::QueueTimeout) => (Outcome::RejectedQueueTimeout, "over capacity: queue timeout"),
    };
    m.count(outcome);
    error(status(code), msg)
}

/// `{"error": msg}` with this status. Every error chokepoint itself writes goes through here.
pub fn error(code: StatusCode, msg: &str) -> Response {
    (code, axum::Json(serde_json::json!({ "error": msg }))).into_response()
}

/// A JSON body given as text, e.g. a configured `error_body`.
fn raw_json(code: StatusCode, body: &str) -> Response {
    (code, [(header::CONTENT_TYPE, "application/json")], body.to_string()).into_response()
}
