//! HTTP-level tests: the real router, driven in-process with a paused clock,
//! so simulated latency costs no wall time and timings are exact.

use super::*;
use axum::body::to_bytes;
use axum::body::{Body, Bytes};
use axum::http::Request;
use axum::http::{HeaderMap, StatusCode};
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;
use tokio::time::Instant;
use tower::ServiceExt;

fn state(yaml: &str) -> Arc<AppState> {
    let cfg = yaml_serde::from_str::<Config>(yaml).unwrap().validate().unwrap();
    new_state(cfg, None)
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Resp {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("not JSON ({e}): {}", self.body))
    }
}

async fn call(st: &Arc<AppState>, method: &str, uri: &str, headers: &[(&str, &str)], body: &str) -> Resp {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = app(st.clone()).oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Resp { status, headers, body: String::from_utf8(bytes.to_vec()).unwrap() }
}

async fn get(st: &Arc<AppState>, uri: &str) -> Resp {
    call(st, "GET", uri, &[], "").await
}

fn spawn_get(st: &Arc<AppState>, uri: &'static str) -> tokio::task::JoinHandle<Resp> {
    let st = st.clone();
    tokio::spawn(async move { get(&st, uri).await })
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

fn counter(st: &AppState, name: &str) -> u64 {
    st.metrics.counters().find(|(k, _)| *k == name).unwrap().1
}

const SLOW_ONE_SLOT: &str = "
capacity: { max_concurrency: 1, queue_size: 0, queue_timeout_ms: 100 }
latency: { dist: fixed, ms: 1000 }
errors: { error_rate: 0 }
routes: [{ path: /slow }]
";

// ---------- routing ----------

#[test]
fn route_matching() {
    let cfg = yaml_serde::from_str::<Config>(
        "routes:
           - { method: POST, path: /orders/:id }
           - { method: '*', path: /orders/:id/items/:item }
           - { path: /files/* }
           - { path: /exact }",
    )
    .unwrap()
    .validate()
    .unwrap();
    let find = |m: &str, p: &str| {
        let headers = HeaderMap::new();
        let ctx = template::Ctx::new(m, p, None, &[], &headers, b"");
        service::match_route(&cfg.routes, &ctx).map(|(r, ps)| (r.path.clone(), ps))
    };

    let (path, params) = find("post", "/orders/A%2042").unwrap();
    assert_eq!(path, "/orders/:id");
    assert_eq!(params, [("id".to_string(), "A 42".to_string())], "method is case-insensitive, params URL-decoded");
    assert!(find("GET", "/orders/1").is_none(), "method must match");
    assert_eq!(find("DELETE", "/orders/1/items/9").unwrap().1.len(), 2, "'*' matches any method");
    assert_eq!(find("GET", "/files/a/b/c.txt").unwrap().0, "/files/*");
    assert_eq!(find("GET", "/exact/").unwrap().0, "/exact", "trailing slash is ignored");
    assert!(find("GET", "/exact/more").is_none());
    assert!(find("GET", "/").is_none());
}

#[tokio::test(start_paused = true)]
async fn unknown_path_is_404_and_counted() {
    let st = state("routes: [{ path: /known }]");
    let r = get(&st, "/unknown").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(counter(&st, "not_found"), 1);
}

// ---------- responses ----------

#[tokio::test(start_paused = true)]
async fn renders_templated_response() {
    let st = state(
        r#"
latency: { dist: none }
errors: { error_rate: 0 }
routes:
  - method: POST
    path: /v1/orders/:id
    status: 201
    headers: { X-Tenant: "{{header.x-tenant | upper}}", X-Static: yes }
    body: >-
      {"id":"{{path.id}}","name":"{{body.customer.name}}","qty":{{body.items[0].qty | json}},
       "page":"{{query.page | default:'1'}}","method":"{{method}}"}
"#,
    );
    let r = call(
        &st,
        "POST",
        "/v1/orders/42?x=1",
        &[("x-tenant", "acme")],
        r#"{"customer":{"name":"Ali \"V\""},"items":[{"qty":3}]}"#,
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(r.headers["x-tenant"], "ACME");
    assert_eq!(r.headers["x-static"], "yes");
    assert_eq!(r.headers["content-type"], "application/json");
    assert_eq!(r.json(), serde_json::json!({"id":"42","name":"Ali \"V\"","qty":3,"page":"1","method":"POST"}));
    assert_eq!(counter(&st, "ok"), 1);
}

#[tokio::test(start_paused = true)]
async fn request_data_cannot_add_headers() {
    let st = state(
        "latency: { dist: none }\nerrors: { error_rate: 0 }\nroutes: [{ path: /h, headers: { X-Echo: '{{body.note}}' } }]",
    );
    let r = call(&st, "POST", "/h", &[], r#"{"note":"a\r\nSet-Cookie: x=1"}"#).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(!r.headers.contains_key("x-echo"));
    assert!(!r.headers.contains_key("set-cookie"));
}

// ---------- rate limit and capacity ----------

#[tokio::test(start_paused = true)]
async fn rate_limit_rejects_with_retry_after() {
    let st = state(
        "rate_limit: { rps: 0.001, burst: 1 }\nlatency: { dist: none }\nerrors: { error_rate: 0 }\nroutes: [{ path: /r }]",
    );
    assert_eq!(get(&st, "/r").await.status, StatusCode::OK);
    let r = get(&st, "/r").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.headers["retry-after"], "1");
    assert_eq!(counter(&st, "rejected_rate_limit"), 1);
}

#[tokio::test(start_paused = true)]
async fn full_queue_is_rejected_immediately() {
    let st = state(SLOW_ONE_SLOT);
    let first = spawn_get(&st, "/slow");
    until(|| st.in_flight() == 1).await;

    let r = get(&st, "/slow").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(r.body.contains("queue full"));
    assert_eq!(counter(&st, "rejected_queue_full"), 1);

    assert_eq!(first.await.unwrap().status, StatusCode::OK);
    assert_eq!(st.in_flight(), 0);
}

#[tokio::test(start_paused = true)]
async fn queued_request_times_out() {
    let st = state(SLOW_ONE_SLOT);
    let mut cfg = (**st.cfg.load()).clone();
    cfg.capacity.queue_size = 5;
    st.cfg.store(Arc::new(cfg));

    let first = spawn_get(&st, "/slow");
    until(|| st.in_flight() == 1).await;
    let started = Instant::now();
    let r = get(&st, "/slow").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(r.body.contains("queue timeout"));
    assert_eq!(started.elapsed(), Duration::from_millis(100));
    assert_eq!(first.await.unwrap().status, StatusCode::OK);
}

#[tokio::test(start_paused = true)]
async fn disconnecting_client_frees_its_slot() {
    let st = state(SLOW_ONE_SLOT);
    let first = spawn_get(&st, "/slow");
    until(|| st.in_flight() == 1).await;
    first.abort();
    until(|| st.in_flight() == 0).await;
    assert_eq!(counter(&st, "client_gone"), 1);
    assert_eq!(get(&st, "/slow").await.status, StatusCode::OK);
}

#[tokio::test(start_paused = true)]
async fn finish_mode_keeps_the_slot_until_the_work_is_done() {
    let st = state(&format!("abandoned_requests: finish\n{SLOW_ONE_SLOT}"));
    let started = Instant::now();
    let first = spawn_get(&st, "/slow");
    until(|| st.in_flight() == 1).await;
    first.abort();
    until(|| counter(&st, "client_gone") == 1).await;
    assert_eq!(st.in_flight(), 1, "the client is gone, the worker is still busy");
    assert_eq!(get(&st, "/slow").await.status, StatusCode::SERVICE_UNAVAILABLE, "so the next request is refused");

    tokio::time::sleep(Duration::from_millis(1000).saturating_sub(started.elapsed()) + Duration::from_millis(1)).await;
    until(|| st.in_flight() == 0).await;
    assert_eq!(get(&st, "/slow").await.status, StatusCode::OK, "free again once the work ended");
}

#[tokio::test(start_paused = true)]
async fn a_client_that_gives_up_in_the_queue_leaves_it() {
    let st = state(
        "capacity: { max_concurrency: 1, queue_size: 5, queue_timeout_ms: 0 }\nlatency: { dist: fixed, ms: 1000 }\nerrors: { error_rate: 0 }\nroutes: [{ path: /slow }]",
    );
    let first = spawn_get(&st, "/slow");
    until(|| st.in_flight() == 1).await;
    let waiting = spawn_get(&st, "/slow");
    until(|| st.queued() == 1).await;
    waiting.abort();
    until(|| st.queued() == 0).await;
    assert_eq!(counter(&st, "client_gone"), 1);
    assert_eq!(first.await.unwrap().status, StatusCode::OK);
    assert_eq!(counter(&st, "ok"), 1);
}

// ---------- latency and faults ----------

#[tokio::test(start_paused = true)]
async fn latency_route_override_and_load_curve() {
    let st = state(
        "capacity: { max_concurrency: 0 }
latency: { dist: fixed, ms: 1000 }
load_curve: [{ above_inflight: 1, extra_ms: 500 }]
errors: { error_rate: 0 }
routes:
  - { path: /fast, latency: { dist: fixed, ms: 50 } }
  - { path: /slow }",
    );
    let t = Instant::now();
    get(&st, "/fast").await;
    assert_eq!(t.elapsed(), Duration::from_millis(50), "route latency overrides the global one");

    let t = Instant::now();
    get(&st, "/slow").await;
    assert_eq!(t.elapsed(), Duration::from_millis(1000), "one in flight: no load penalty");

    // second request arrives while the first holds a slot: 2 in flight > 1
    let first = spawn_get(&st, "/slow");
    until(|| st.in_flight() == 1).await;
    let t = Instant::now();
    get(&st, "/slow").await;
    assert_eq!(t.elapsed(), Duration::from_millis(1500));
    first.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn injected_errors_and_hangs() {
    let st = state(
        r#"
latency: { dist: fixed, ms: 20 }
routes:
  - { path: /err, errors: { error_rate: 1, error_status: 502, error_body: '{"e":1}' } }
  - { path: /hang, errors: { hang_rate: 1, hang_ms: 5000 } }
"#,
    );
    let r = get(&st, "/err").await;
    assert_eq!((r.status, r.body.as_str()), (StatusCode::BAD_GATEWAY, r#"{"e":1}"#));
    assert_eq!(counter(&st, "error_injected"), 1);

    let t = Instant::now();
    let r = get(&st, "/hang").await;
    assert_eq!(r.status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(t.elapsed(), Duration::from_millis(5000));
    assert_eq!(counter(&st, "hang_injected"), 1);
}

// ---------- admin API ----------

#[tokio::test(start_paused = true)]
async fn patch_put_and_get_config() {
    let st = state("routes: [{ path: /a }]");

    let r = call(&st, "PATCH", "/__admin/config", &[], r#"{"capacity":{"max_concurrency":7}}"#).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["capacity"]["max_concurrency"], 7);
    assert_eq!(r.json()["capacity"]["queue_size"], 1000, "untouched fields keep their values");
    assert_eq!(r.json()["routes"][0]["path"], "/a");

    let r = call(&st, "PATCH", "/__admin/config", &[], "rate_limit:\n  rps: 5\n").await;
    assert_eq!(r.status, StatusCode::OK, "YAML is accepted");
    assert_eq!(get(&st, "/__admin/config").await.json()["rate_limit"]["rps"], 5.0);

    let r = call(&st, "PUT", "/__admin/config", &[], "routes: [{ path: /b }]").await;
    assert_eq!(r.status, StatusCode::OK);
    let now = get(&st, "/__admin/config").await.json();
    assert_eq!(now["capacity"]["max_concurrency"], 100, "PUT resets what it does not mention");
    assert_eq!(now["routes"][0]["path"], "/b");

    // A whole config file can be PUT as is: its listen address is ignored, not shown as if it applied.
    let r = call(&st, "PUT", "/__admin/config", &[], "listen: 10.0.0.1:9999\nroutes: [{ path: /c }]").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["listen"], "0.0.0.0:8080");
    assert_eq!(r.json()["routes"][0]["path"], "/c");
}

#[tokio::test(start_paused = true)]
async fn invalid_admin_changes_are_rejected_and_change_nothing() {
    let st = state("routes: [{ path: /a }]");
    let before = get(&st, "/__admin/config").await.body;
    for (method, body) in [
        ("PATCH", r#"{"errors":{"error_rate":3}}"#),
        ("PATCH", r#"{"capacity":{"max_concurrncy":3}}"#),
        ("PATCH", r#"{"routes":[{"path":"/x","body":"{{random.int(9, 1)}}"}]}"#),
        ("PATCH", "{not json or yaml: ["),
        ("PUT", "latency: { dist: warp }"),
    ] {
        let r = call(&st, method, "/__admin/config", &[], body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{method} {body}");
        assert!(r.json()["error"].is_string());
    }
    assert_eq!(get(&st, "/__admin/config").await.body, before);
}

#[tokio::test(start_paused = true)]
async fn reload_reads_the_config_file() {
    let st = state("routes: [{ path: /a }]");
    let r = call(&st, "POST", "/__admin/reload", &[], "").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "no file to reload");

    let path = std::env::temp_dir().join(format!("chokepoint-test-{}.yaml", std::process::id()));
    std::fs::write(&path, "capacity: { max_concurrency: 3 }").unwrap();
    let st = new_state(load_file(&path).unwrap(), Some(path.clone()));
    std::fs::write(&path, "capacity: { max_concurrency: 9 }").unwrap();
    let r = call(&st, "POST", "/__admin/reload", &[], "").await;
    assert_eq!(r.json()["capacity"]["max_concurrency"], 9);

    std::fs::write(&path, "capacity: { max_concurrency: -1 }").unwrap();
    let r = call(&st, "POST", "/__admin/reload", &[], "").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(get(&st, "/__admin/config").await.json()["capacity"]["max_concurrency"], 9);

    std::fs::remove_file(&path).unwrap();
    assert!(load_file(&path).unwrap_err().contains("cannot read"));
}

#[tokio::test(start_paused = true)]
async fn stats_and_metrics() {
    let st = state("latency: { dist: none }\nerrors: { error_rate: 0 }\nroutes: [{ path: /a }]");
    get(&st, "/a").await;
    get(&st, "/a").await;
    get(&st, "/missing").await;

    let s = get(&st, "/__admin/stats").await.json();
    assert_eq!(s["in_flight"], 0);
    assert_eq!(s["queued"], 0);
    assert_eq!(s["requests"]["ok"], 2);
    assert_eq!(s["requests"]["not_found"], 1);

    let m = get(&st, "/metrics").await;
    assert!(m.headers["content-type"].to_str().unwrap().starts_with("text/plain"));
    assert!(m.body.contains("chokepoint_requests_total{outcome=\"ok\"} 2"));
    assert!(m.body.contains("chokepoint_response_seconds_count 2"));
}

// ---------- per-route limits ----------

const ROUTE_LIMITS: &str = "
capacity: { max_concurrency: 10 }
latency: { dist: fixed, ms: 1000 }
errors: { error_rate: 0 }
routes:
  - { path: /pay, capacity: { max_concurrency: 1, queue_size: 0 } }
  - { path: /search, latency: { dist: none }, rate_limit: { rps: 0.001, burst: 1, status: 503 } }
  - { path: /other }
";

#[tokio::test(start_paused = true)]
async fn route_capacity_is_its_own_pool() {
    let st = state(ROUTE_LIMITS);
    let first = spawn_get(&st, "/pay");
    until(|| st.in_flight() == 1).await;

    let r = get(&st, "/pay").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(r.body.contains("route over capacity: queue full"));
    assert_eq!(counter(&st, "rejected_route_queue_full"), 1);
    assert_eq!(counter(&st, "rejected_queue_full"), 0, "the service-wide pool still has room");

    assert_eq!(get(&st, "/other").await.status, StatusCode::OK, "other routes are not affected");
    assert_eq!(first.await.unwrap().status, StatusCode::OK);
}

#[tokio::test(start_paused = true)]
async fn route_slots_also_count_against_the_service() {
    let st = state(
        "capacity: { max_concurrency: 1, queue_size: 0 }
latency: { dist: fixed, ms: 1000 }
errors: { error_rate: 0 }
routes:
  - { path: /pay, capacity: { max_concurrency: 5 } }
  - { path: /other }",
    );
    let first = spawn_get(&st, "/pay");
    until(|| st.in_flight() == 1).await;
    let r = get(&st, "/other").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(counter(&st, "rejected_queue_full"), 1);
    first.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn route_rate_limit_is_separate() {
    let st = state(ROUTE_LIMITS);
    assert_eq!(get(&st, "/search").await.status, StatusCode::OK);
    let r = get(&st, "/search").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "route status is used");
    assert_eq!(r.headers["retry-after"], "1");
    assert_eq!(r.json()["error"], "route rate limit exceeded");
    assert_eq!(counter(&st, "rejected_route_rate_limit"), 1);
    assert_eq!(get(&st, "/other").await.status, StatusCode::OK);
}

#[tokio::test(start_paused = true)]
async fn patch_keeps_route_counts_and_raising_the_limit_frees_waiters() {
    let st = state(
        "latency: { dist: fixed, ms: 1000 }
errors: { error_rate: 0 }
routes:
  - { path: /pay, capacity: { max_concurrency: 1, queue_size: 5, queue_timeout_ms: 0 } }",
    );
    let first = spawn_get(&st, "/pay");
    let route = || st.cfg.load().routes[0].state.clone();
    until(|| route().gate.in_flight.load(SeqCst) == 1).await;

    // an unrelated change must not reset the route's in-flight count
    let r = call(&st, "PATCH", "/__admin/config", &[], r#"{"latency":{"dist":"fixed","ms":2000}}"#).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(route().gate.in_flight.load(SeqCst), 1);

    let second = spawn_get(&st, "/pay");
    until(|| route().gate.queued.load(SeqCst) == 1).await;

    // raising the route's limit lets the waiting request in, while the first still runs
    let patch = r#"{"routes":[{"path":"/pay","capacity":{"max_concurrency":2,"queue_size":5,"queue_timeout_ms":0}}]}"#;
    assert_eq!(call(&st, "PATCH", "/__admin/config", &[], patch).await.status, StatusCode::OK);
    until(|| route().gate.in_flight.load(SeqCst) == 2).await;
    assert!(!first.is_finished());

    assert_eq!(first.await.unwrap().status, StatusCode::OK);
    assert_eq!(second.await.unwrap().status, StatusCode::OK);
    assert_eq!(route().gate.in_flight.load(SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn route_limits_in_stats_and_metrics() {
    let st = state(ROUTE_LIMITS);
    let first = spawn_get(&st, "/pay");
    until(|| st.in_flight() == 1).await;

    let s = get(&st, "/__admin/stats").await.json();
    assert_eq!(s["routes"]["* /pay"]["in_flight"], 1);
    assert_eq!(s["routes"]["* /search"]["queued"], 0);
    assert!(s["routes"]["* /other"].get("in_flight").is_none(), "routes without limits have no slot counts");

    let m = get(&st, "/metrics").await.body;
    assert!(m.contains("chokepoint_route_in_flight{route=\"* /pay\"} 1"), "{m}");
    assert!(m.contains("chokepoint_route_config_max_concurrency{route=\"* /pay\"} 1"));
    assert!(m.contains("chokepoint_requests_total{outcome=\"rejected_route_rate_limit\"} 0"));
    first.await.unwrap();
}

// ---------- response variants ----------

const VARIANTS: &str = r#"
latency: { dist: fixed, ms: 100 }
errors: { error_rate: 0 }
routes:
  - method: POST
    path: /pay/:id
    status: 201
    headers: { X-Base: base, X-Kind: default }
    echo_headers: [x-request-id, x-correlation-id]
    body: '{"status":"APPROVED","id":"{{path.id}}"}'
    responses:
      - when: { body.amount: { gt: 10000 } }
        status: 402
        headers: { X-Kind: limit }
        body: '{"error":"limit exceeded","amount":{{body.amount | json}}}'
        latency: { dist: fixed, ms: 5 }
      - when: { header.x-tenant: blocked, body.amount: { exists: true } }
        status: 403
      - when: { path.id: { matches: '^test-' }, query.mode: { in: [a, b] } }
        body: '{"status":"TEST"}'
"#;

#[tokio::test(start_paused = true)]
async fn first_matching_variant_wins_and_inherits_from_the_route() {
    let st = state(VARIANTS);
    let t = Instant::now();
    let r = call(&st, "POST", "/pay/1", &[("x-tenant", "blocked")], r#"{"amount":"20000"}"#).await;
    assert_eq!(r.status, StatusCode::PAYMENT_REQUIRED, "string \"20000\" compares as a number; first match wins");
    assert_eq!(r.json(), serde_json::json!({"error":"limit exceeded","amount":"20000"}));
    assert_eq!((r.headers["x-kind"].to_str().unwrap(), r.headers["x-base"].to_str().unwrap()), ("limit", "base"));
    assert_eq!(t.elapsed(), Duration::from_millis(5), "variant latency is used");

    let r = call(&st, "POST", "/pay/1", &[("x-tenant", "blocked")], r#"{"amount":5}"#).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.json()["status"], "APPROVED", "body inherited from the route");

    let r = call(&st, "POST", "/pay/1", &[("x-tenant", "blocked")], "{}").await;
    assert_eq!(r.status, StatusCode::CREATED, "all conditions must hold");

    let r = call(&st, "POST", "/pay/test-9?mode=b", &[], "").await;
    assert_eq!((r.status, r.json()["status"].as_str()), (StatusCode::CREATED, Some("TEST")));
    let r = call(&st, "POST", "/pay/test-9?mode=c", &[], "").await;
    assert_eq!(r.json()["status"], "APPROVED");

    let t = Instant::now();
    let r = call(&st, "POST", "/pay/7", &[("x-request-id", "r-1")], "").await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(r.json(), serde_json::json!({"status":"APPROVED","id":"7"}));
    assert_eq!(r.headers["x-kind"], "default");
    assert_eq!(r.headers["x-request-id"], "r-1", "echoed");
    assert!(!r.headers.contains_key("x-correlation-id"), "only echoed when present");
    assert_eq!(t.elapsed(), Duration::from_millis(100));
}

#[tokio::test(start_paused = true)]
async fn weighted_variants_follow_their_weights() {
    let st = state(
        "latency: { dist: none }
errors: { error_rate: 0 }
routes:
  - path: /w
    responses:
      - { when: { query.force: yes }, status: 418 }
      - { weight: 9, status: 200 }
      - { weight: 1, status: 404 }",
    );
    let mut not_found = 0;
    for _ in 0..2000 {
        match get(&st, "/w").await.status {
            StatusCode::NOT_FOUND => not_found += 1,
            StatusCode::OK => {}
            other => panic!("unexpected {other}"),
        }
    }
    assert!((120..=280).contains(&not_found), "about 10% expected, got {not_found}/2000");
    assert_eq!(get(&st, "/w?force=yes").await.status, StatusCode::IM_A_TEAPOT, "conditions come before weights");
}

#[test]
fn matchers() {
    use crate::matching;
    let cases: &[(&str, &str, bool)] = &[
        (r#"{"n": 5}"#, "body.n: 5", true),
        (r#"{"n": 5}"#, "body.n: '5'", true),
        (r#"{"n": "5.0"}"#, "body.n: 5", true),
        (r#"{"b": true}"#, "body.b: 'true'", true),
        (r#"{"n": 5}"#, "body.n: { ne: 5 }", false),
        (r#"{}"#, "body.n: { ne: 5 }", true),
        (r#"{"n": 5}"#, "body.n: { gte: 5, lt: 6 }", true),
        (r#"{"n": 5}"#, "body.n: { lte: 4 }", false),
        (r#"{"n": "abc"}"#, "body.n: { gt: 1 }", false),
        (r#"{}"#, "body.n: { gt: 1 }", false),
        (r#"{"s": "b"}"#, "body.s: { in: [a, b] }", true),
        (r#"{"s": "c"}"#, "body.s: { not_in: [a, b] }", true),
        (r#"{}"#, "body.s: { not_in: [a] }", true),
        (r#"{"s": "hello world"}"#, "body.s: { contains: world }", true),
        (r#"{"tags": ["x", 2]}"#, "body.tags: { contains: 2 }", true),
        (r#"{"tags": ["x"]}"#, "body.tags: { contains: y }", false),
        (r#"{"o": {"a": 1}}"#, "body.o: { contains: a }", false),
        (r#"{"e": "a@example.com"}"#, "body.e: { matches: '@example\\.com$' }", true),
        (r#"{"e": null}"#, "body.e: { exists: false }", true),
        (r#"{"e": 1}"#, "body.e: { exists: true }", true),
        (r#"{"o": {"a": 1}}"#, "body.o: { eq: { a: 1 } }", true),
    ];
    for (body, when, expected) in cases {
        let map: serde_json::Map<String, serde_json::Value> = yaml_serde::from_str(when).unwrap();
        let conds = matching::compile(&map, &[]).unwrap();
        let headers = HeaderMap::new();
        let ctx = template::Ctx::new("POST", "/", None, &[], &headers, body.as_bytes());
        assert_eq!(matching::all_match(&conds, &ctx), *expected, "{when} on {body}");
    }
}

// ---------- timeline ----------

const TIMELINE: &str = "
capacity: { max_concurrency: 50 }
routes: [{ path: /a }]
timeline:
  autostart: false
  steps:
    - { at: 1s, patch: { capacity: { max_concurrency: 7 } } }
    - { at: 3s, reset: true }
";

fn max_concurrency(st: &AppState) -> usize {
    st.cfg.load().capacity.max_concurrency
}

#[tokio::test(start_paused = true)]
async fn timeline_applies_steps_then_resets() {
    let st = state(TIMELINE);
    assert_eq!(get(&st, "/__admin/timeline").await.json()["running"], false);

    let r = call(&st, "POST", "/__admin/timeline/start", &[], "").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!((r.json()["running"].as_bool(), r.json()["total"].as_u64()), (Some(true), Some(2)));

    tokio::time::sleep(Duration::from_millis(999)).await;
    assert_eq!(max_concurrency(&st), 50);
    tokio::time::sleep(Duration::from_millis(2)).await;
    until(|| max_concurrency(&st) == 7).await;

    // a manual change in between is fine; reset goes back to the start config
    call(&st, "PATCH", "/__admin/config", &[], r#"{"capacity":{"max_concurrency":9}}"#).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    until(|| max_concurrency(&st) == 50).await;

    let s = get(&st, "/__admin/timeline").await.json();
    until(|| !get_running(&st)).await;
    assert_eq!(s["applied"], 2);
    assert_eq!(s["steps"][0]["state"], "applied");
    assert_eq!(s["skipped"], 0);
    let m = get(&st, "/metrics").await.body;
    assert!(m.contains("chokepoint_timeline_applied_steps 2"));
    assert!(m.contains("chokepoint_timeline_running 0"));
}

fn get_running(st: &AppState) -> bool {
    timeline::gauges(st).running
}

#[tokio::test(start_paused = true)]
async fn timeline_stop_and_restart() {
    let st = state(TIMELINE);
    call(&st, "POST", "/__admin/timeline/start", &[], "").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let r = call(&st, "POST", "/__admin/timeline/stop", &[], "").await;
    assert_eq!(r.json()["running"], false);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(max_concurrency(&st), 50, "a stopped timeline applies nothing");

    // starting again begins from zero; starting twice replaces the first run
    call(&st, "POST", "/__admin/timeline/start", &[], "").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    call(&st, "POST", "/__admin/timeline/start", &[], "").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(max_concurrency(&st), 50, "the restart pushed step 1 to t=1.6s");
    tokio::time::sleep(Duration::from_millis(500)).await;
    until(|| max_concurrency(&st) == 7).await;
}

#[tokio::test(start_paused = true)]
async fn timeline_start_needs_steps() {
    let st = state("routes: [{ path: /a }]");
    let r = call(&st, "POST", "/__admin/timeline/start", &[], "").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(call(&st, "POST", "/__admin/timeline/stop", &[], "").await.status, StatusCode::OK);
}

// ---------- network faults ----------

/// Like `call`, but keeps a body that fails to arrive, and times the whole transfer.
async fn call_raw(st: &Arc<AppState>, uri: &str) -> (StatusCode, HeaderMap, Result<Bytes, String>, Duration) {
    let t = Instant::now();
    let resp = app(st.clone()).oneshot(Request::get(uri).body(Body::empty()).unwrap()).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let body = to_bytes(resp.into_body(), usize::MAX).await.map_err(|e| e.to_string());
    (status, headers, body, t.elapsed())
}

const NETWORK: &str = r#"
latency: { dist: none }
errors: { error_rate: 0 }
network: { reset_rate: 1 }
routes:
  - { path: /reset }
  - { path: /cut, body: '0123456789', content_type: text/plain, network: { truncate_rate: 1 } }
  - { path: /slow, body: '{{random.string(1000)}}', content_type: text/plain, network: { bytes_per_sec: 500 } }
  - { path: /cut-slow, body: '0123456789', network: { truncate_rate: 1, bytes_per_sec: 5 } }
  - { path: /clean, network: {} }
"#;

#[tokio::test(start_paused = true)]
async fn network_reset_sends_nothing() {
    let st = state(NETWORK);
    let (_, headers, body, _) = call_raw(&st, "/reset").await;
    assert!(body.is_err(), "the body fails before any byte");
    assert!(!headers.contains_key("content-type"), "no response headers either");
    assert_eq!(st.metrics.fault_count(metrics::NetFault::Reset), 1);
    assert_eq!(counter(&st, "ok"), 1, "still counted under its outcome");
}

#[tokio::test(start_paused = true)]
async fn network_truncate_announces_full_length_then_fails() {
    let st = state(NETWORK);
    let (status, headers, body, _) = call_raw(&st, "/cut").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-length"], "10");
    assert!(body.is_err());
    assert_eq!(st.metrics.fault_count(metrics::NetFault::Truncated), 1);

    let (_, _, body, took) = call_raw(&st, "/cut-slow").await;
    assert!(body.is_err());
    assert!(took >= Duration::from_secs(1), "5 bytes at 5 B/s before the cut, took {took:?}");
}

#[tokio::test(start_paused = true)]
async fn network_throttle_limits_body_speed() {
    let st = state(NETWORK);
    let (status, headers, body, took) = call_raw(&st, "/slow").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-length"], "1000");
    assert_eq!(body.unwrap().len(), 1000);
    assert_eq!(took, Duration::from_secs(2));
    assert_eq!(st.metrics.fault_count(metrics::NetFault::Throttled), 1);

    let (_, _, body, took) = call_raw(&st, "/clean").await;
    assert_eq!((body.unwrap().as_ref(), took), (b"{}".as_ref(), Duration::ZERO), "route override turns faults off");

    let s = get(&st, "/__admin/stats").await.json();
    assert_eq!(s["network_faults"]["throttled"], 1);
    assert!(get(&st, "/metrics").await.body.contains("chokepoint_network_faults_total{kind=\"throttled\"} 1"));
}

// ---------- import command ----------

#[test]
fn import_command() {
    let dir = std::env::temp_dir().join(format!("chokepoint-import-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("out.yaml");
    let s = |v: &str| v.to_string();

    assert_eq!(run_import(&[]), 2, "spec missing");
    assert_eq!(run_import(&[s("a"), s("-x"), s("b")]), 2, "unknown flag");
    assert_eq!(run_import(&[s("does-not-exist.yaml")]), 1);
    assert_eq!(run_import(&[s("examples/orders-api.yaml")]), 0, "to stdout");
    assert_eq!(run_import(&[s("examples/orders-api.yaml"), s("-o"), out.display().to_string()]), 0);
    assert!(load_file(&out).is_ok(), "the written file loads");
    let again = [s("examples/orders-api.yaml"), s("-o"), out.display().to_string()];
    assert_eq!(run_import(&again), 1, "an existing file is not overwritten");
    assert_eq!(run_import(&[again.to_vec(), vec![s("--force")]].concat()), 0, "unless forced");
    let bad_out = dir.join("missing-dir").join("out.yaml");
    assert_eq!(run_import(&[s("examples/orders-api.yaml"), s("--output"), bad_out.display().to_string()]), 1);
    std::fs::write(dir.join("sw.yaml"), "swagger: '2.0'").unwrap();
    assert_eq!(run_import(&[dir.join("sw.yaml").display().to_string()]), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn timeline_step_that_no_longer_applies_is_skipped() {
    let st = state(
        "routes: [{ path: /a }]
errors: { error_rate: 0 }
timeline:
  autostart: false
  steps: [{ at: 1s, patch: { errors: { hang_rate: 0.6 } } }]",
    );
    call(&st, "POST", "/__admin/timeline/start", &[], "").await;
    // A PATCH that would break a configured step is refused...
    let r = call(&st, "PATCH", "/__admin/config", &[], r#"{"errors":{"error_rate":0.5}}"#).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // ...but a config without that timeline is fine, while the old timeline keeps running.
    let r =
        call(&st, "PATCH", "/__admin/config", &[], r#"{"errors":{"error_rate":0.5},"timeline":{"steps":[]}}"#).await;
    assert_eq!(r.status, StatusCode::OK);
    tokio::time::sleep(Duration::from_secs(2)).await;
    until(|| !get_running(&st)).await;

    let s = get(&st, "/__admin/timeline").await.json();
    assert_eq!((s["applied"].as_u64(), s["skipped"].as_u64()), (Some(0), Some(1)));
    assert_eq!(s["steps"][0]["state"], "skipped");
    assert!(s["steps"][0]["error"].as_str().unwrap().contains("must not exceed 1"));
    assert_eq!(st.cfg.load().errors.hang_rate, 0.0, "nothing applied");
    assert!(get(&st, "/metrics").await.body.contains("chokepoint_timeline_skipped_steps 1"));
}

/// Without serialised changes, two PATCHes at once can both start from the old config,
/// and the one that lands last silently drops the other's change.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_config_changes_are_not_lost() {
    let patches = [
        r#"{"capacity":{"max_concurrency":7}}"#,
        r#"{"capacity":{"queue_size":77}}"#,
        r#"{"capacity":{"queue_timeout_ms":777}}"#,
        r#"{"rate_limit":{"burst":3}}"#,
        r#"{"errors":{"error_status":599}}"#,
        r#"{"errors":{"hang_ms":5}}"#,
        r#"{"network":{"bytes_per_sec":9}}"#,
        r#"{"latency":{"dist":"fixed","ms":1}}"#,
    ];
    for _ in 0..20 {
        let st = state("routes: [{ path: /a }]");
        let tasks: Vec<_> = patches
            .into_iter()
            .map(|p| {
                let st = st.clone();
                tokio::spawn(async move { call(&st, "PATCH", "/__admin/config", &[], p).await.status })
            })
            .collect();
        for t in tasks {
            assert_eq!(t.await.unwrap(), StatusCode::OK);
        }
        let c = st.cfg.load();
        assert_eq!(
            (c.capacity.max_concurrency, c.capacity.queue_size, c.capacity.queue_timeout_ms, c.rate_limit.burst),
            (7, 77, 777, 3.0)
        );
        assert_eq!((c.errors.error_status, c.errors.hang_ms, c.network.bytes_per_sec), (599, 5, 9));
        assert!(matches!(c.latency, config::Latency::Fixed { ms } if ms == 1.0));
    }
}

// ---------- pods and load balancing ----------

fn pod_requests(st: &AppState) -> Vec<u64> {
    st.pods.load().iter().map(|p| p.requests.load(SeqCst)).collect()
}

#[tokio::test(start_paused = true)]
async fn round_robin_spreads_requests_evenly() {
    let st = state("pods: { count: 3 }\nlatency: { dist: none }\nerrors: { error_rate: 0 }\nroutes: [{ path: /a }]");
    for _ in 0..9 {
        assert_eq!(get(&st, "/a").await.status, StatusCode::OK);
    }
    assert_eq!(pod_requests(&st), [3, 3, 3]);
}

#[tokio::test(start_paused = true)]
async fn random_balancer_uses_every_pod() {
    let st = state(
        "pods: { count: 4, balancer: random }\nlatency: { dist: none }\nerrors: { error_rate: 0 }\nroutes: [{ path: /a }]",
    );
    for _ in 0..400 {
        get(&st, "/a").await;
    }
    let counts = pod_requests(&st);
    assert!(counts.iter().all(|c| (50..=150).contains(c)), "about 100 each: {counts:?}");
}

#[tokio::test(start_paused = true)]
async fn each_pod_has_its_own_slots() {
    let st = state(
        "pods: { count: 3 }
capacity: { max_concurrency: 1, queue_size: 0 }
latency: { dist: fixed, ms: 1000 }
errors: { error_rate: 0 }
routes: [{ path: /slow }]",
    );
    let running: Vec<_> = (0..3).map(|_| spawn_get(&st, "/slow")).collect();
    until(|| st.in_flight() == 3).await;
    // capacity is per pod: 3 pods x 1 slot are busy, so the 4th request (pod 0 again) is refused
    let r = get(&st, "/slow").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    for t in running {
        assert_eq!(t.await.unwrap().status, StatusCode::OK);
    }
}

const SICK_POD: &str = "
pods:
  count: 2
  balancer: BALANCER
  overrides: [{ pod: 1, latency: { dist: fixed, ms: 5000 } }]
latency: { dist: fixed, ms: 10 }
errors: { error_rate: 0 }
routes: [{ path: /a }]
";

#[tokio::test(start_paused = true)]
async fn round_robin_keeps_sending_to_a_sick_pod() {
    let st = state(&SICK_POD.replace("BALANCER", "round_robin"));
    let mut tasks = Vec::new();
    for _ in 0..10 {
        tasks.push(spawn_get(&st, "/a"));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(pod_requests(&st), [5, 5], "half of the traffic lands on the slow pod");
    let t = Instant::now();
    for task in tasks {
        task.await.unwrap();
    }
    assert!(t.elapsed() >= Duration::from_millis(4000), "callers wait for the sick pod");
}

#[tokio::test(start_paused = true)]
async fn least_connections_avoids_a_sick_pod() {
    let st = state(&SICK_POD.replace("BALANCER", "least_connections"));
    let mut tasks = Vec::new();
    for _ in 0..10 {
        tasks.push(spawn_get(&st, "/a"));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let counts = pod_requests(&st);
    assert_eq!(counts[1], 1, "the stuck pod keeps its one request, new ones go elsewhere: {counts:?}");
    for task in tasks {
        task.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn pod_overrides_for_errors_and_capacity() {
    let st = state(
        r#"
pods:
  count: 2
  overrides:
    - { pod: 0, errors: { error_rate: 1, error_status: 500, error_body: '{"pod":0}' } }
    - { pod: 1, capacity: { max_concurrency: 0, queue_size: 0, reject_status: 429 } }
latency: { dist: none }
errors: { error_rate: 0 }
routes: [{ path: /a }]
"#,
    );
    let first = get(&st, "/a").await;
    assert_eq!((first.status, first.body.as_str()), (StatusCode::INTERNAL_SERVER_ERROR, r#"{"pod":0}"#));
    assert_eq!(get(&st, "/a").await.status, StatusCode::OK, "pod 1: unlimited slots, no errors");
}

#[tokio::test(start_paused = true)]
async fn changing_the_pod_count_keeps_existing_pods() {
    let st = state(
        "pods: { count: 2 }
capacity: { max_concurrency: 1, queue_size: 5, queue_timeout_ms: 0 }
latency: { dist: fixed, ms: 1000 }
errors: { error_rate: 0 }
routes: [{ path: /slow }]",
    );
    let first = spawn_get(&st, "/slow");
    until(|| st.in_flight() == 1).await;
    let pod0 = st.pods.load()[0].clone();

    let r = call(&st, "PATCH", "/__admin/config", &[], r#"{"pods":{"count":3}}"#).await;
    assert_eq!(r.status, StatusCode::OK);
    let pods = st.pods.load();
    assert_eq!(pods.len(), 3);
    assert!(Arc::ptr_eq(&pods[0], &pod0), "pod 0 keeps its state");
    assert_eq!(pods[0].gate.in_flight.load(SeqCst), 1);

    call(&st, "PATCH", "/__admin/config", &[], r#"{"pods":{"count":1}}"#).await;
    assert_eq!(st.pods.load().len(), 1);
    assert_eq!(first.await.unwrap().status, StatusCode::OK, "a request on a removed pod still finishes");
}

#[tokio::test(start_paused = true)]
async fn pods_in_stats_and_metrics() {
    let st = state("pods: { count: 2 }\nlatency: { dist: none }\nerrors: { error_rate: 0 }\nroutes: [{ path: /a }]");
    for _ in 0..3 {
        get(&st, "/a").await;
    }
    let s = get(&st, "/__admin/stats").await.json();
    assert_eq!(s["pods"][0]["requests"], 2);
    assert_eq!(s["pods"][1]["requests"], 1);
    let m = get(&st, "/metrics").await.body;
    assert!(m.contains("chokepoint_pod_requests_total{pod=\"0\"} 2"), "{m}");
    assert!(m.contains("chokepoint_config_pods 2"));
    let single = state("routes: [{ path: /a }]");
    assert!(!get(&single, "/metrics").await.body.contains("chokepoint_pod_"), "no per-pod series for one pod");
}

#[tokio::test(start_paused = true)]
async fn request_log_does_not_change_responses() {
    let st = state(
        "log_requests: true\nlatency: { dist: none }\nerrors: { error_rate: 0 }\nroutes: [{ path: /a/:id, body: '{\"id\":\"{{path.id}}\"}' }]",
    );
    let r = get(&st, "/a/7?x=1").await;
    assert_eq!((r.status, r.json()["id"].as_str()), (StatusCode::OK, Some("7")));
    assert_eq!(get(&st, "/missing").await.status, StatusCode::NOT_FOUND);
    assert_eq!(counter(&st, "ok"), 1);
    assert_eq!(counter(&st, "not_found"), 1);
}

#[test]
fn chosen_response_is_labelled_for_the_request_log() {
    let st = state(
        "routes:
  - path: /orders
    responses:
      - { when: { body.amount: { gt: 100 } }, status: 402 }
      - { when: { header.x-scenario: decline }, status: 422 }
      - { weight: 1 }",
    );
    let cfg = st.cfg.load();
    let compiled = cfg.routes[0].compiled.as_ref().unwrap();
    let label = |headers: &HeaderMap, body: &str| {
        let ctx = template::Ctx::new("POST", "/orders", None, &[], headers, body.as_bytes());
        compiled.select(&ctx).label.clone()
    };
    let none = HeaderMap::new();
    let mut decline = HeaderMap::new();
    decline.insert("x-scenario", "decline".parse().unwrap());
    assert_eq!(label(&none, r#"{"amount":500}"#), "responses[0]");
    assert_eq!(label(&decline, r#"{"amount":5}"#), "responses[1]");
    assert_eq!(label(&none, r#"{"amount":5}"#), "responses[2]");
    assert_eq!(compiled.default.label, "default");
}

#[tokio::test(start_paused = true)]
async fn admin_api_refuses_requests_from_web_pages() {
    let st = state("capacity: { max_concurrency: 5 }");
    let patch = r#"{"capacity":{"max_concurrency":1}}"#;
    // A cross-site page (CSRF) and a rebound domain both send Origin or Sec-Fetch-Site.
    for headers in [
        &[("Origin", "https://evil.example")][..],
        &[("Origin", "null")][..],
        &[("Sec-Fetch-Site", "cross-site")][..],
        &[("Sec-Fetch-Site", "same-origin"), ("Host", "rebound.example:8080")][..],
    ] {
        let r = call(&st, "PATCH", "/__admin/config", headers, patch).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{headers:?}");
        assert_eq!(r.json()["error"], "the admin API does not accept requests from web pages");
        assert_eq!(call(&st, "POST", "/__admin/timeline/stop", headers, "").await.status, StatusCode::FORBIDDEN);
        assert_eq!(call(&st, "GET", "/__admin/config", headers, "").await.status, StatusCode::FORBIDDEN);
        assert_eq!(call(&st, "GET", "/metrics", headers, "").await.status, StatusCode::FORBIDDEN);
    }
    assert_eq!(st.cfg.load().capacity.max_concurrency, 5, "nothing was changed");

    // A URL typed into the browser's address bar still works, and so do curl and scripts.
    assert_eq!(call(&st, "GET", "/__admin/stats", &[("Sec-Fetch-Site", "none")], "").await.status, StatusCode::OK);
    assert_eq!(call(&st, "PATCH", "/__admin/config", &[], patch).await.status, StatusCode::OK);
    assert_eq!(st.cfg.load().capacity.max_concurrency, 1);

    // Simulated routes are not affected: the system under test may well be a browser.
    let r =
        call(&st, "GET", "/anything", &[("Origin", "https://app.example"), ("Sec-Fetch-Site", "cross-site")], "").await;
    assert_ne!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test(start_paused = true)]
async fn routes_can_share_a_path_and_split_by_when() {
    // SOAP style: every operation is a POST to the same address.
    let st = state(
        r#"
        routes:
          - path: /soap
            when: { header.soapaction: Register }
            body: register
            rate_limit: { rps: 1, burst: 1 }
          - path: /soap
            when: { body: { matches: '<SendStart' } }
            body: send-start
            errors: { error_rate: 1, error_status: 503 }
          - path: /soap
            body: other
        "#,
    );
    let soap = |action: &'static str, body: &'static str| {
        let st = st.clone();
        async move { call(&st, "POST", "/soap", &[("SOAPAction", action)], body).await }
    };

    let r = soap("Register", "<Register/>").await;
    assert_eq!((r.status, r.body.as_str()), (StatusCode::OK, "register"));
    assert_eq!(soap("Register", "").await.status, StatusCode::TOO_MANY_REQUESTS, "Register has its own rate limit");
    assert_eq!(soap("Status", "").await.body, "other", "the others are not limited by it");
    assert_eq!(
        soap("SendStart", "<SendStart id='1'/>").await.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "only SendStart fails"
    );
    assert_eq!(soap("Status", "<Status/>").await.status, StatusCode::OK);

    // Each route keeps its own state across config changes, keyed by its `when` too.
    let keys: Vec<String> = st.cfg.load().routes.iter().map(config::Route::key).collect();
    assert_eq!(keys[0], r#"* /soap when {"header.soapaction":"Register"}"#);
    assert!(!Arc::ptr_eq(&st.cfg.load().routes[0].state, &st.cfg.load().routes[2].state));

    let bad = "routes: [{ path: /orders/:id, when: { path.id: '1' } }]";
    let e = yaml_serde::from_str::<Config>(bad).unwrap().validate().unwrap_err();
    assert!(e.contains("cannot use path parameters"), "{e}");
}

#[tokio::test(start_paused = true)]
async fn stats_and_metrics_per_route_and_response() {
    let st = state(
        r#"
        routes:
          - path: /soap
            when: { header.soapaction: Register }
            responses: [{ when: { query.fail: { exists: true } }, status: 500 }]
            rate_limit: { rps: 1, burst: 2 }
          - path: /other
        "#,
    );
    let register = |q: &'static str| {
        let st = st.clone();
        async move { call(&st, "POST", q, &[("SOAPAction", "Register")], "").await.status }
    };
    assert_eq!(register("/soap").await, StatusCode::OK);
    assert_eq!(register("/soap?fail").await, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(register("/soap").await, StatusCode::TOO_MANY_REQUESTS);
    get(&st, "/other").await;

    let key = r#"* /soap when {"header.soapaction":"Register"}"#;
    let s = get(&st, "/__admin/stats").await.json();
    assert_eq!(s["routes"][key]["requests"], serde_json::json!({ "ok": 2, "rejected_route_rate_limit": 1 }));
    assert_eq!(s["routes"][key]["responses"], serde_json::json!({ "default": 1, "responses[0]": 1 }));
    assert_eq!(s["routes"]["* /other"]["requests"]["ok"], 1, "routes without limits are listed too");

    // The counters belong to the route, so they survive a config change that keeps it.
    assert_eq!(call(&st, "PATCH", "/__admin/config", &[], r#"{"log_requests":true}"#).await.status, StatusCode::OK);
    let m = get(&st, "/metrics").await.body;
    let label = r#"route="* /soap when {\"header.soapaction\":\"Register\"}""#;
    for line in [
        format!("chokepoint_route_requests_total{{{label},outcome=\"ok\"}} 2"),
        format!("chokepoint_route_requests_total{{{label},outcome=\"rejected_route_rate_limit\"}} 1"),
        format!("chokepoint_route_responses_total{{{label},response=\"responses[0]\"}} 1"),
        format!("chokepoint_route_response_seconds_count{{{label}}} 2"),
        format!("chokepoint_route_response_seconds_bucket{{{label},le=\"+Inf\"}} 2"),
        format!("chokepoint_route_queue_wait_seconds_count{{{label}}} 2"),
        format!("chokepoint_route_queue_wait_seconds_bucket{{{label},le=\"+Inf\"}} 2"),
        "chokepoint_route_requests_total{route=\"* /other\",outcome=\"ok\"} 1".to_string(),
    ] {
        assert!(m.lines().any(|l| l == line), "missing line: {line}\n{m}");
    }
}

#[tokio::test(start_paused = true)]
async fn body_file_is_read_from_config_files_only() {
    let dir = std::env::temp_dir().join(format!("chokepoint-body-file-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("wsdl")).unwrap();
    std::fs::write(dir.join("wsdl/service.wsdl"), r#"<soap:address location="http://{{header.host}}/soap"/>"#).unwrap();
    std::fs::write(dir.join("fault.xml"), "<Fault/>").unwrap();
    let config = dir.join("config.yaml");
    std::fs::write(
        &config,
        "routes:\n  - path: /soap\n    content_type: text/xml\n    body_file: wsdl/service.wsdl\n    \
         responses: [{ when: { query.fail: { exists: true } }, body_file: fault.xml }]\n",
    )
    .unwrap();

    let st = new_state(load_file(&config).unwrap(), Some(config.clone()));
    let r = call(&st, "GET", "/soap?wsdl", &[("Host", "mock:8080")], "").await;
    assert_eq!(r.body, r#"<soap:address location="http://mock:8080/soap"/>"#, "the file is a template");
    assert_eq!(get(&st, "/soap?fail").await.body, "<Fault/>");
    assert_eq!(call(&st, "POST", "/__admin/reload", &[], "").await.status, StatusCode::OK, "reload reads it again");

    // The admin API has no authentication, so it must not be a way to read host files.
    for change in [
        ("PUT", "routes: [{ path: /x, body_file: /etc/hosts }]"),
        ("PATCH", r#"{"routes":[{"path":"/x","body_file":"/etc/hosts"}]}"#),
    ] {
        let r = call(&st, change.0, "/__admin/config", &[], change.1).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", change.0);
        assert!(r.body.contains("body_file can only be used in a config file"), "{}", r.body);
    }

    std::fs::remove_file(dir.join("fault.xml")).unwrap();
    assert!(load_file(&config).unwrap_err().contains("fault.xml"), "a missing file is an error");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn random_key_and_seed_make_draws_repeatable() {
    let config = r#"
        seed: 7
        routes:
          - method: POST
            path: /pay
            random_key: '{{body.id}}'
            body: '{"tx":"{{uuid}}","n":{{random.int(1, 1000000)}}}'
            responses: [{ weight: 1 }, { weight: 1, status: 503 }]
          - path: /any
            body: '{{random.int(1, 1000000)}}'
        "#;
    let pay = |st: &Arc<AppState>, id: &str| {
        let (st, body) = (st.clone(), format!(r#"{{"id":"{id}"}}"#));
        async move {
            let r = call(&st, "POST", "/pay", &[], &body).await;
            format!("{} {}", r.status, r.body)
        }
    };

    let st = state(config);
    let first = pay(&st, "order-1").await;
    for _ in 0..5 {
        assert_eq!(pay(&st, "order-1").await, first, "a retry of the same order gets the same answer");
    }
    let others: std::collections::HashSet<String> =
        futures_util::future::join_all((2..12).map(|i| pay(&st, &format!("order-{i}")))).await.into_iter().collect();
    assert!(others.len() > 1, "other keys get other draws");

    // Another run with the same seed: the same key gets the same answer; another seed, another.
    assert_eq!(pay(&state(config), "order-1").await, first);
    assert_ne!(pay(&state(&config.replace("seed: 7", "seed: 8")), "order-1").await, first);

    // Without a random_key, the seed repeats a run sent one request at a time.
    let run = |st: Arc<AppState>| async move {
        let mut out = vec![];
        for _ in 0..5 {
            out.push(get(&st, "/any").await.body);
        }
        out
    };
    assert_eq!(run(state(config)).await, run(state(config)).await);
    assert_ne!(run(state(&config.replace("seed: 7", ""))).await, run(state(&config.replace("seed: 7", ""))).await);
}

#[test]
fn command_line_arguments() {
    let parse = |s: &str| parse_run_args(&s.split_whitespace().map(String::from).collect::<Vec<_>>());
    let run = |config: Option<&str>, host: Option<&str>, port: Option<u16>| {
        Ok(Cli::Run(RunArgs { config: config.map(PathBuf::from), host: host.map(String::from), port }))
    };
    assert_eq!(parse(""), run(None, None, None));
    assert_eq!(parse("c.yaml"), run(Some("c.yaml"), None, None));
    assert_eq!(parse("--version"), Ok(Cli::Version));
    assert_eq!(parse("c.yaml -v"), Ok(Cli::Version), "anywhere");
    assert_eq!(parse("-h"), Ok(Cli::Help));
    assert_eq!(parse("--host 127.0.0.1 c.yaml"), run(Some("c.yaml"), Some("127.0.0.1"), None));
    assert_eq!(parse("c.yaml --host=::1 --port 81"), run(Some("c.yaml"), Some("::1"), Some(81)));
    assert_eq!(parse("-p 9000"), run(None, None, Some(9000)));
    for (bad, msg) in [
        ("--port", "--port needs a value"),
        ("-p 70000", "--port must be a number"),
        ("--host 127.0.0.1:9000", "use --port for the port"),
        ("--listen x", "unknown option --listen"),
        ("a.yaml b.yaml", "only one config file"),
    ] {
        let e = parse(bad).unwrap_err();
        assert!(e.contains(msg), "{bad}: {e}");
    }

    let addr = |cfg: &str, host: Option<&str>, port: Option<u16>| listen_address(cfg, host, port);
    assert_eq!(addr("0.0.0.0:8080", None, None), "0.0.0.0:8080");
    assert_eq!(addr("0.0.0.0:8080", Some("127.0.0.1"), None), "127.0.0.1:8080", "the host alone");
    assert_eq!(addr("0.0.0.0:8080", None, Some(9000)), "0.0.0.0:9000", "the port alone");
    assert_eq!(addr("0.0.0.0:8080", Some("localhost"), Some(81)), "localhost:81");
    assert_eq!(addr("0.0.0.0:8080", Some("::1"), None), "[::1]:8080");
    assert_eq!(addr("[::]:7000", Some("[::1]"), None), "[::1]:7000");
    assert_eq!(addr("[::]:7000", None, Some(9000)), "[::]:9000");
    assert_eq!(addr("127.0.0.1", None, None), "127.0.0.1:8080", "a config listen without a port gets 8080");
}

#[tokio::test(start_paused = true)]
async fn route_names_label_metrics_and_stats() {
    let st = state(
        r#"
        routes:
          - name: register
            path: /soap
            when: { header.soapaction: { contains: '/Register"' } }
          - path: /soap
        "#,
    );
    call(&st, "POST", "/soap", &[("SOAPAction", r#""urn:x/Register""#)], "").await;
    get(&st, "/soap").await;

    let s = get(&st, "/__admin/stats").await.json();
    assert_eq!(s["routes"]["register"]["requests"]["ok"], 1);
    assert_eq!(s["routes"]["* /soap"]["requests"]["ok"], 1);
    let m = get(&st, "/metrics").await.body;
    assert!(m.lines().any(|l| l == r#"chokepoint_route_requests_total{route="register",outcome="ok"} 1"#), "{m}");

    for (bad, err) in [
        ("routes: [{ name: a, path: /x }, { name: a, path: /y }]", "route name 'a' is used by another route"),
        ("routes: [{ name: '* /y', path: /x }, { path: /y }]", "route name '* /y' is used by another route"),
        ("routes: [{ name: ' ', path: /x }]", "name must be non-empty"),
    ] {
        let e = yaml_serde::from_str::<Config>(bad).unwrap().validate().unwrap_err();
        assert!(e.contains(err), "{bad}: {e}");
    }
}

#[tokio::test(start_paused = true)]
async fn startup_lists_the_routes_and_admin_endpoints() {
    let cfg = yaml_serde::from_str::<Config>(
        r#"
        routes:
          - { method: get, path: /v1/health }
          - { name: register, method: POST, path: /soap, when: { header.soapaction: Register } }
          - { method: POST, path: /soap, when: { body: { matches: '<SendStart' }, query.debug: { exists: true } } }
          - { path: /files/* }
        "#,
    )
    .unwrap()
    .validate()
    .unwrap();
    let list = route_list(&cfg);
    assert!(
        list.starts_with(
            "routes:\n  GET     /v1/health\n  POST    /soap  (header.soapaction = Register)  [register]\n  \
             POST    /soap  (body matches <SendStart, query.debug exists true)\n  *       /files/*\nadmin (no authentication"
        ),
        "{list}"
    );
    assert!(list.ends_with("  GET     /metrics\n"), "{list}");

    // Every admin endpoint listed is served (not 404 or 405).
    let st = state("timeline: { steps: [{ at: 1h, reset: true }] }");
    for (method, path) in admin::ENDPOINTS {
        let body = if method == "GET" || method == "POST" { "" } else { "{}" };
        let r = call(&st, method, path, &[], body).await;
        assert!(
            ![StatusCode::NOT_FOUND, StatusCode::METHOD_NOT_ALLOWED].contains(&r.status),
            "{method} {path}: {}",
            r.status
        );
    }
}

#[tokio::test(start_paused = true)]
async fn response_counts_survive_a_change_that_adds_variants() {
    let st = state("routes: [{ path: /a, responses: [{ when: { query.v: '1' }, status: 201 }] }]");
    get(&st, "/a").await;
    get(&st, "/a?v=1").await;
    let patch = r#"{"routes":[{"path":"/a","responses":[{"when":{"query.v":"1"},"status":201},{"when":{"query.v":"2"},"status":202}]}]}"#;
    assert_eq!(call(&st, "PATCH", "/__admin/config", &[], patch).await.status, StatusCode::OK);
    assert_eq!(get(&st, "/a?v=2").await.status, StatusCode::ACCEPTED);
    let s = get(&st, "/__admin/stats").await.json();
    assert_eq!(
        s["routes"]["* /a"]["responses"],
        serde_json::json!({ "default": 1, "responses[0]": 1, "responses[1]": 1 })
    );
}

#[test]
fn admin_paths_cannot_be_routes() {
    for path in ["/metrics", "/metrics/", "/__admin", "/__admin/config", "/__admin/anything/else"] {
        let e =
            yaml_serde::from_str::<Config>(&format!("routes: [{{ path: '{path}' }}]")).unwrap().validate().unwrap_err();
        assert!(e.contains("reserved for chokepoint's admin API"), "{path}: {e}");
    }
    for path in ["/metrics/orders", "/v1/metrics", "/admin"] {
        assert!(
            yaml_serde::from_str::<Config>(&format!("routes: [{{ path: '{path}' }}]")).unwrap().validate().is_ok(),
            "{path}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn not_found_says_whether_a_when_did_not_hold() {
    let st = state("routes: [{ method: POST, path: /soap, when: { header.soapaction: Register } }]");
    let r = call(&st, "POST", "/soap", &[("SOAPAction", "Other")], "").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(r.json()["error"].as_str().unwrap().contains("its `when` does not hold"), "{}", r.body);
    for (method, path) in [("GET", "/soap"), ("POST", "/other")] {
        let r = call(&st, method, path, &[], "").await;
        assert_eq!(r.json()["error"], "no route configured for this method and path", "{method} {path}");
    }
}

#[test]
fn detects_shadowed_routes() {
    let warnings = |yaml: &str| {
        let cfg = yaml_serde::from_str::<Config>(yaml).unwrap().validate().unwrap();
        shadow_warnings(&cfg)
    };
    assert_eq!(
        warnings("routes: [{ method: GET, path: /v1/* }, { method: GET, path: /v1/orders }]"),
        vec!["route 'GET /v1/orders' is shadowed by earlier route 'GET /v1/*' and will never match"]
    );
    assert_eq!(warnings("routes: [{ path: /v1/:id }, { method: GET, path: /v1/latest }]").len(), 1);
    assert_eq!(warnings("routes: [{ path: /v1/:a }, { path: /v1/:b }]").len(), 1);

    // Safe orderings and cases where later routes remain reachable.
    for ok in [
        "routes: [{ method: GET, path: /v1/latest }, { method: GET, path: /v1/:id }]",
        "routes: [{ method: POST, path: /soap, when: { header.soapaction: A } }, { method: POST, path: /soap }]",
        "routes: [{ method: POST, path: /v1/orders }, { method: GET, path: /v1/orders }]",
        "routes: [{ method: GET, path: /v1/orders }, { path: /v1/orders }]",
        "routes: [{ path: /v1/:id }, { path: /v1/* }]",
        "routes: [{ path: /v1/a/b }, { path: /v1/a }]",
        "routes: [{ path: /v1/a }, { path: /v1/a/b }]",
        "routes: [{ path: /v1/a }, { path: /v1/b }]",
    ] {
        assert!(warnings(ok).is_empty(), "{ok}: {:?}", warnings(ok));
    }
}

#[test]
fn check_command() {
    assert_eq!(run_check(&[]), 2);
    assert_eq!(run_check(&["a.yaml".into(), "b.yaml".into()]), 2);
    assert_eq!(run_check(&["/no/such/chokepoint-config.yaml".into()]), 1);

    let path = std::env::temp_dir().join(format!("chokepoint-check-{}.yaml", std::process::id()));
    std::fs::write(&path, "routes:\n  - path: /v1/*\n  - path: /v1/orders\n").unwrap();
    assert_eq!(run_check(&[path.to_string_lossy().into_owned()]), 0);
    std::fs::write(&path, "unknown_field: true\n").unwrap();
    assert_eq!(run_check(&[path.to_string_lossy().into_owned()]), 1);
    std::fs::remove_file(&path).unwrap();
}
