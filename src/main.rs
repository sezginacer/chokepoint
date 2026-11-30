mod config;
mod generators;
mod matching;
mod network;
mod openapi;
mod sim;
mod template;
#[cfg(test)]
mod tests;

use arc_swap::ArcSwap;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use config::{Config, Route};
use sim::{Gate, GateError, Metrics, TokenBucket};
use std::{path::PathBuf, sync::Arc, sync::atomic::Ordering::SeqCst, time::Duration};
use tokio::time::Instant;

struct AppState {
    cfg: ArcSwap<Config>,
    gate: Gate,
    bucket: TokenBucket,
    metrics: Metrics,
    config_path: Option<PathBuf>,
    timeline: std::sync::Mutex<TimelineRun>,
}

/// The running timeline, if any.
#[derive(Default)]
struct TimelineRun {
    task: Option<tokio::task::JoinHandle<()>>,
    started: Option<Instant>,
    steps: Vec<config::TimelineStep>,
    applied: Arc<std::sync::atomic::AtomicUsize>,
}

type St = State<Arc<AppState>>;

fn load_file(path: &PathBuf) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_yaml::from_str::<Config>(&text).map_err(|e| format!("bad config: {e}"))?.validate()
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("-h" | "--help") => {
            println!("{USAGE}");
            return;
        }
        Some("import") => std::process::exit(run_import(&args[1..])),
        _ => {}
    }
    let config_path = args.first().map(PathBuf::from);
    let cfg = match &config_path {
        Some(p) => load_file(p).unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(1);
        }),
        None => Config::default(),
    };
    let listen = cfg.listen.clone();
    println!(
        "chokepoint listening on {listen} | max_concurrency={} queue_size={} rate_limit_rps={} routes={}",
        cfg.capacity.max_concurrency,
        cfg.capacity.queue_size,
        cfg.rate_limit.rps,
        cfg.routes.len()
    );

    let autostart = cfg.timeline.autostart && !cfg.timeline.steps.is_empty();
    let state = new_state(cfg, config_path);
    if autostart {
        start_timeline(&state);
    }
    let app = app(state);
    let listener = tokio::net::TcpListener::bind(&listen).await.unwrap_or_else(|e| {
        eprintln!("cannot listen on {listen}: {e}");
        std::process::exit(1);
    });
    axum::serve(listener, app).await.unwrap();
}

const USAGE: &str = "chokepoint: simulates an external service for load testing

Usage:
  chokepoint [config.yaml]                          run the service
  chokepoint import <openapi.yaml> [-o out.yaml] [--force]
                                                    write a config from an OpenAPI 3 spec;
                                                    --force overwrites an existing file";

/// `chokepoint import spec.yaml [-o out.yaml] [--force]`; returns the exit code.
fn run_import(args: &[String]) -> i32 {
    let force = args.iter().any(|a| a == "--force");
    let rest: Vec<&String> = args.iter().filter(|a| *a != "--force").collect();
    let (spec, out) = match rest.as_slice() {
        [spec] => (*spec, None),
        [spec, flag, out] if *flag == "-o" || *flag == "--output" => (*spec, Some(*out)),
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    if let Some(path) = out {
        if !force && std::path::Path::new(path).exists() {
            eprintln!("{path} already exists; add --force to overwrite it");
            return 1;
        }
    }
    let result = std::fs::read_to_string(spec)
        .map_err(|e| format!("cannot read {spec}: {e}"))
        .and_then(|text| openapi::import(&text, spec));
    match (result, out) {
        (Ok(yaml), None) => {
            print!("{yaml}");
            0
        }
        (Ok(yaml), Some(path)) => match std::fs::write(path, yaml) {
            Ok(()) => {
                eprintln!("wrote {path}");
                0
            }
            Err(e) => {
                eprintln!("cannot write {path}: {e}");
                1
            }
        },
        (Err(e), _) => {
            eprintln!("{e}");
            1
        }
    }
}

fn new_state(cfg: Config, config_path: Option<PathBuf>) -> Arc<AppState> {
    Arc::new(AppState {
        cfg: ArcSwap::from_pointee(cfg),
        gate: Gate::default(),
        bucket: TokenBucket::default(),
        metrics: Metrics::default(),
        config_path,
        timeline: Default::default(),
    })
}

fn app(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/__admin/config", get(get_config).put(put_config).patch(patch_config))
        .route("/__admin/reload", post(reload_config))
        .route("/__admin/stats", get(stats))
        .route("/__admin/timeline", get(timeline_status))
        .route("/__admin/timeline/start", post(timeline_start))
        .route("/__admin/timeline/stop", post(timeline_stop))
        .route("/metrics", get(metrics))
        .fallback(handle)
        .with_state(state)
}

// ---------- simulated service ----------

async fn handle(State(st): St, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let arrived = Instant::now();
    let cfg = st.cfg.load_full();
    let m = &st.metrics;

    let Some((route, params)) = match_route(&cfg.routes, &method, uri.path()) else {
        m.not_found.fetch_add(1, SeqCst);
        return json(StatusCode::NOT_FOUND, r#"{"error":"no route configured for this path"}"#);
    };

    // Route limits first, then the service-wide ones: a route's own pool sits inside the service.
    let rs = route.state.clone();
    if let Some(rl) = &route.rate_limit {
        if !rs.bucket.try_take(rl) {
            m.rejected_route_rate_limit.fetch_add(1, SeqCst);
            return rate_limited(rl.status, "route rate limit exceeded");
        }
    }
    if !st.bucket.try_take(&cfg.rate_limit) {
        m.rejected_rate_limit.fetch_add(1, SeqCst);
        return rate_limited(cfg.rate_limit.status, "rate limit exceeded");
    }

    let _route_permit = match &route.capacity {
        None => None,
        Some(cap) => match rs.gate.acquire(cap, || rs.max_concurrency.load(SeqCst)).await {
            Ok((p, _)) => Some(p),
            Err(e) => {
                let (counter, msg) = match e {
                    GateError::QueueFull => {
                        (&m.rejected_route_queue_full, r#"{"error":"route over capacity: queue full"}"#)
                    }
                    GateError::QueueTimeout => {
                        (&m.rejected_route_queue_timeout, r#"{"error":"route over capacity: queue timeout"}"#)
                    }
                };
                counter.fetch_add(1, SeqCst);
                return json(status(cap.reject_status), msg);
            }
        },
    };

    let (_permit, in_flight) = match st.gate.acquire(&cfg.capacity, || st.cfg.load().capacity.max_concurrency).await {
        Ok(p) => p,
        Err(e) => {
            let (counter, msg) = match e {
                GateError::QueueFull => (&m.rejected_queue_full, r#"{"error":"over capacity: queue full"}"#),
                GateError::QueueTimeout => (&m.rejected_queue_timeout, r#"{"error":"over capacity: queue timeout"}"#),
            };
            counter.fetch_add(1, SeqCst);
            return json(status(cfg.capacity.reject_status), msg);
        }
    };
    m.queue_wait.observe(arrived.elapsed());

    let Some(compiled) = &route.compiled else {
        return json(StatusCode::INTERNAL_SERVER_ERROR, r#"{"error":"route was not compiled"}"#);
    };
    // Pick the response now: a variant may have its own latency. The context is dropped
    // before waiting (it is not Sync) and built again to render.
    let chosen =
        compiled.select(&template::Ctx::new(method.as_str(), uri.path(), uri.query(), &params, &headers, &body));

    let errors = route.errors.as_ref().unwrap_or(&cfg.errors);
    let latency = chosen.latency.as_ref().or(route.latency.as_ref()).unwrap_or(&cfg.latency);
    let delay_ms = sim::sample_ms(latency) + sim::load_extra_ms(&cfg.load_curve, in_flight);
    let roll: f64 = rand::random();

    // A hung request keeps its slot, like a stuck worker in a real service.
    if roll < errors.hang_rate {
        m.hang_injected.fetch_add(1, SeqCst);
        tokio::time::sleep(Duration::from_millis(errors.hang_ms)).await;
        return json(StatusCode::GATEWAY_TIMEOUT, r#"{"error":"injected hang"}"#);
    }

    tokio::time::sleep(Duration::from_secs_f64(delay_ms / 1000.0)).await;

    let resp = if roll < errors.hang_rate + errors.error_rate {
        m.error_injected.fetch_add(1, SeqCst);
        json(status(errors.error_status), &errors.error_body)
    } else {
        m.ok.fetch_add(1, SeqCst);
        let ctx = template::Ctx::new(method.as_str(), uri.path(), uri.query(), &params, &headers, &body);
        build_response(chosen, &ctx)
    };
    m.latency.observe(arrived.elapsed());
    network::shape(resp, route.network.as_ref().unwrap_or(&cfg.network), m).await
}

fn match_route<'a>(routes: &'a [Route], method: &Method, path: &str) -> Option<(&'a Route, Vec<(String, String)>)> {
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

fn build_response(resp: &config::CompiledResponse, ctx: &template::Ctx) -> Response {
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
    let mut r = json(status(code), &serde_json::json!({ "error": msg }).to_string());
    r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    r
}

fn json(code: StatusCode, body: &str) -> Response {
    (code, [(header::CONTENT_TYPE, "application/json")], body.to_string()).into_response()
}

// ---------- admin ----------

fn apply(st: &AppState, new: Config, how: &str) -> Response {
    install(st, new, how);
    Json(&**st.cfg.load()).into_response()
}

/// Makes `new` the live config, keeping route state and waking waiters.
fn install(st: &AppState, mut new: Config, how: &str) {
    new.carry_over_route_state(&st.cfg.load());
    println!(
        "config {how}: max_concurrency={} queue_size={} queue_timeout_ms={} rate_limit_rps={} load_steps={} routes={}",
        new.capacity.max_concurrency,
        new.capacity.queue_size,
        new.capacity.queue_timeout_ms,
        new.rate_limit.rps,
        new.load_curve.len(),
        new.routes.len()
    );
    st.cfg.store(Arc::new(new));
    // waiters re-check against the new limits
    st.gate.wake_all();
    for r in &st.cfg.load().routes {
        r.state.gate.wake_all();
    }
}

fn bad_request(msg: String) -> Response {
    (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": msg }))).into_response()
}

async fn get_config(State(st): St) -> Response {
    Json(&**st.cfg.load()).into_response()
}

/// Replaces the whole config. Accepts JSON or YAML.
async fn put_config(State(st): St, body: Bytes) -> Response {
    match serde_yaml::from_slice::<Config>(&body).map_err(|e| e.to_string()).and_then(Config::validate) {
        Ok(c) => apply(&st, c, "replaced"),
        Err(e) => bad_request(e),
    }
}

/// Changes only the given fields, e.g. {"capacity":{"max_concurrency":20}}. Accepts JSON or YAML.
async fn patch_config(State(st): St, body: Bytes) -> Response {
    let patch: serde_json::Value = match serde_yaml::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad_request(e.to_string()),
    };
    match st.cfg.load().patched(patch) {
        Ok(c) => apply(&st, c, "patched"),
        Err(e) => bad_request(e),
    }
}

async fn reload_config(State(st): St) -> Response {
    let Some(path) = &st.config_path else {
        return bad_request("started without a config file".into());
    };
    match load_file(path) {
        Ok(c) => apply(&st, c, "reloaded"),
        Err(e) => bad_request(e),
    }
}

async fn stats(State(st): St) -> Response {
    let counters: serde_json::Map<_, _> =
        st.metrics.counters().iter().map(|(k, v)| (k.to_string(), (*v).into())).collect();
    let routes: serde_json::Map<_, _> = st
        .cfg
        .load()
        .routes
        .iter()
        .filter(|r| r.has_limits())
        .map(|r| {
            let g = &r.state.gate;
            (r.key(), serde_json::json!({ "in_flight": g.in_flight.load(SeqCst), "queued": g.queued.load(SeqCst) }))
        })
        .collect();
    Json(serde_json::json!({
        "in_flight": st.gate.in_flight.load(SeqCst),
        "queued": st.gate.queued.load(SeqCst),
        "requests": counters,
        "network_faults": st.metrics.network_counters().iter().map(|(k, v)| (k.to_string(), serde_json::Value::from(*v))).collect::<serde_json::Map<_, _>>(),
        "routes": routes,
    }))
    .into_response()
}

async fn metrics(State(st): St) -> Response {
    let mut body = st.metrics.render(&st.gate, &st.cfg.load());
    let (running, applied) = {
        let run = st.timeline.lock().unwrap();
        (run.task.as_ref().is_some_and(|t| !t.is_finished()), run.applied.load(SeqCst))
    };
    body.push_str(&format!(
        "# HELP chokepoint_timeline_running 1 while a timeline is running.\n# TYPE chokepoint_timeline_running gauge\n\
         chokepoint_timeline_running {}\n\
         # HELP chokepoint_timeline_applied_steps Timeline steps applied since it last started.\n\
         # TYPE chokepoint_timeline_applied_steps gauge\nchokepoint_timeline_applied_steps {applied}\n",
        u8::from(running)
    ));
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], body).into_response()
}

// ---------- timeline ----------

/// (Re)starts the timeline of the current config from zero. The config at this moment
/// is what `reset` steps go back to.
fn start_timeline(st: &Arc<AppState>) {
    let base = (**st.cfg.load()).clone();
    let steps = base.timeline.steps.clone();
    let mut run = st.timeline.lock().unwrap();
    if let Some(t) = run.task.take() {
        t.abort();
    }
    let started = Instant::now();
    let applied = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    println!("timeline started: {} steps", steps.len());
    let task = {
        let (st, steps, applied) = (st.clone(), steps.clone(), applied.clone());
        tokio::spawn(async move {
            for (i, step) in steps.iter().enumerate() {
                tokio::time::sleep_until(started + step.at.0).await;
                let how = format!("by timeline step {}/{} at {}", i + 1, steps.len(), step.at);
                let next = match &step.patch {
                    Some(p) if !step.reset => st.cfg.load().patched(p.clone()),
                    _ => Ok(base.clone()),
                };
                match next {
                    Ok(c) => install(&st, c, &how),
                    Err(e) => eprintln!("timeline step {} at {} skipped: {e}", i + 1, step.at),
                }
                applied.store(i + 1, SeqCst);
            }
            println!("timeline finished");
        })
    };
    *run = TimelineRun { task: Some(task), started: Some(started), steps, applied };
}

fn timeline_json(st: &AppState) -> serde_json::Value {
    let run = st.timeline.lock().unwrap();
    let applied = run.applied.load(SeqCst);
    let steps: Vec<_> = run
        .steps
        .iter()
        .enumerate()
        .map(|(i, s)| serde_json::json!({ "at": s.at, "applied": i < applied, "reset": s.reset, "patch": s.patch }))
        .collect();
    serde_json::json!({
        "running": run.task.as_ref().is_some_and(|t| !t.is_finished()),
        "elapsed_s": run.started.map(|s| s.elapsed().as_secs_f64()),
        "applied": applied,
        "total": run.steps.len(),
        "steps": steps,
        "configured_steps": st.cfg.load().timeline.steps.len(),
    })
}

async fn timeline_status(State(st): St) -> Response {
    Json(timeline_json(&st)).into_response()
}

async fn timeline_start(State(st): St) -> Response {
    if st.cfg.load().timeline.steps.is_empty() {
        return bad_request("the current config has no timeline steps".into());
    }
    start_timeline(&st);
    Json(timeline_json(&st)).into_response()
}

async fn timeline_stop(State(st): St) -> Response {
    if let Some(t) = st.timeline.lock().unwrap().task.take() {
        t.abort();
        println!("timeline stopped");
    }
    Json(timeline_json(&st)).into_response()
}
