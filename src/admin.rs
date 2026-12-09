//! The admin API: config changes, stats, metrics and timeline control.

use crate::config::Config;
use crate::service::error;
use crate::{AppState, load_file, timeline};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;

type St = State<Arc<AppState>>;

/// The endpoints `router` serves, for the startup message. A test keeps the two in step.
pub const ENDPOINTS: [(&str, &str); 9] = [
    ("GET", "/__admin/config"),
    ("PUT", "/__admin/config"),
    ("PATCH", "/__admin/config"),
    ("POST", "/__admin/reload"),
    ("GET", "/__admin/stats"),
    ("GET", "/__admin/timeline"),
    ("POST", "/__admin/timeline/start"),
    ("POST", "/__admin/timeline/stop"),
    ("GET", "/metrics"),
];

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/__admin/config", get(get_config).put(put_config).patch(patch_config))
        .route("/__admin/reload", post(reload_config))
        .route("/__admin/stats", get(stats))
        .route("/__admin/timeline", get(timeline_status))
        .route("/__admin/timeline/start", post(timeline_start))
        .route("/__admin/timeline/stop", post(timeline_stop))
        .route("/metrics", get(metrics))
        .route_layer(axum::middleware::from_fn(refuse_web_pages))
}

/// The admin API has no authentication, so a web page open in the browser of someone
/// who can reach chokepoint must not be able to use it: a cross-site form or `fetch`
/// (CSRF), or a page on a domain rebound to chokepoint's address (DNS rebinding).
/// Browsers mark those requests with `Origin` or `Sec-Fetch-Site`; curl, scripts and
/// Prometheus send neither. A URL typed into the address bar (`Sec-Fetch-Site: none`)
/// still works, so the stats can be opened in a browser.
async fn refuse_web_pages(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let h = req.headers();
    let from_page = h.contains_key(header::ORIGIN) || h.get("sec-fetch-site").is_some_and(|v| v != "none");
    if from_page {
        return error(StatusCode::FORBIDDEN, "the admin API does not accept requests from web pages");
    }
    next.run(req).await
}

fn bad_request(msg: String) -> Response {
    error(StatusCode::BAD_REQUEST, &msg)
}

/// The new config, or why it was refused.
fn reply(result: Result<Arc<Config>, String>) -> Response {
    match result {
        Ok(c) => Json(&*c).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn get_config(State(st): St) -> Response {
    Json(&**st.cfg.load()).into_response()
}

/// Replaces the whole config. Accepts JSON or YAML.
async fn put_config(State(st): St, body: Bytes) -> Response {
    let new = yaml_serde::from_slice::<Config>(&body).map_err(|e| e.to_string()).and_then(Config::validate);
    reply(new.and_then(|c| st.change("replaced", |_| Ok(c))))
}

/// Changes only the given fields, e.g. {"capacity":{"max_concurrency":20}}. Accepts JSON or YAML.
async fn patch_config(State(st): St, body: Bytes) -> Response {
    let patch: serde_json::Value = match yaml_serde::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad_request(e.to_string()),
    };
    reply(st.change("patched", |current| current.patched(patch)))
}

async fn reload_config(State(st): St) -> Response {
    let Some(path) = &st.config_path else {
        return bad_request("started without a config file".into());
    };
    reply(st.change("reloaded", |_| load_file(path)))
}

async fn stats(State(st): St) -> Response {
    let counters: serde_json::Map<_, _> = st.metrics.counters().map(|(k, v)| (k.to_string(), v.into())).collect();
    let routes: serde_json::Map<_, _> = st
        .cfg
        .load()
        .routes
        .iter()
        .map(|r| {
            let stats = &r.state.stats;
            let mut v = serde_json::json!({
                "requests": stats.outcomes().collect::<std::collections::BTreeMap<_, _>>(),
                "responses": stats.responses(),
            });
            if r.has_limits() {
                let g = &r.state.gate;
                v["in_flight"] = g.in_flight.load(SeqCst).into();
                v["queued"] = g.queued.load(SeqCst).into();
            }
            (r.key(), v)
        })
        .collect();
    let pods: Vec<_> = st
        .pods
        .load()
        .iter()
        .enumerate()
        .map(|(i, p)| {
            serde_json::json!({
                "pod": i,
                "in_flight": p.gate.in_flight.load(SeqCst),
                "queued": p.gate.queued.load(SeqCst),
                "requests": p.requests.load(SeqCst),
            })
        })
        .collect();
    Json(serde_json::json!({
        "in_flight": st.in_flight(),
        "queued": st.queued(),
        "pods": pods,
        "requests": counters,
        "network_faults": st.metrics.fault_counters().map(|(k, v)| (k.to_string(), serde_json::Value::from(v))).collect::<serde_json::Map<_, _>>(),
        "routes": routes,
    }))
    .into_response()
}

async fn metrics(State(st): St) -> Response {
    let body = st.metrics.render(&st.pods.load(), &st.cfg.load(), timeline::gauges(&st));
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], body).into_response()
}

async fn timeline_status(State(st): St) -> Response {
    Json(timeline::status(&st)).into_response()
}

async fn timeline_start(State(st): St) -> Response {
    if st.cfg.load().timeline.steps.is_empty() {
        return bad_request("the current config has no timeline steps".into());
    }
    timeline::start(&st);
    Json(timeline::status(&st)).into_response()
}

async fn timeline_stop(State(st): St) -> Response {
    timeline::stop(&st);
    Json(timeline::status(&st)).into_response()
}
