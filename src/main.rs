mod admin;
mod config;
mod generators;
mod matching;
mod metrics;
mod network;
mod openapi;
mod response;
mod service;
mod sim;
mod template;
#[cfg(test)]
mod tests;
mod timeline;

use arc_swap::ArcSwap;
use axum::Router;
use config::Config;
use metrics::Metrics;
use sim::{PodState, TokenBucket};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Everything a request or an admin call needs, shared by all of them.
struct AppState {
    cfg: ArcSwap<Config>,
    /// Held while the config is replaced, so two changes at once cannot overwrite each other.
    change_lock: Mutex<()>,
    /// One entry per pod; existing pods keep their state when the count changes.
    pods: ArcSwap<Vec<Arc<PodState>>>,
    /// Numbers requests for `seed` when their route has no `random_key`.
    seeded_requests: std::sync::atomic::AtomicU64,
    /// Round-robin position of the load balancer.
    next_pod: std::sync::atomic::AtomicUsize,
    bucket: TokenBucket,
    metrics: Metrics,
    config_path: Option<PathBuf>,
    timeline: Mutex<timeline::Run>,
}

impl AppState {
    /// Replaces the live config with `next(current)`. Changes are applied one at a time,
    /// route state carries over, and requests waiting for a slot see the new limits.
    fn change(&self, how: &str, next: impl FnOnce(&Config) -> Result<Config, String>) -> Result<Arc<Config>, String> {
        let _one_at_a_time = self.change_lock.lock().unwrap();
        let current = self.cfg.load_full();
        let mut new = next(&current)?;
        // The socket is bound once at startup; a new value would only be shown, never used.
        new.listen.clone_from(&current.listen);
        new.carry_over_route_state(&current);
        eprintln!(
            "config {how}: max_concurrency={} queue_size={} queue_timeout_ms={} rate_limit_rps={} load_steps={} routes={}",
            new.capacity.max_concurrency,
            new.capacity.queue_size,
            new.capacity.queue_timeout_ms,
            new.rate_limit.rps,
            new.load_curve.len(),
            new.routes.len()
        );
        let new = Arc::new(new);
        self.resize_pods(new.pods.count);
        self.cfg.store(new.clone());
        for p in self.pods.load().iter() {
            p.gate.wake_all();
        }
        for r in &new.routes {
            r.state.gate.wake_all();
        }
        Ok(new)
    }
}

impl AppState {
    /// Grows or shrinks the pod list, keeping the pods that stay.
    fn resize_pods(&self, count: usize) {
        let current = self.pods.load();
        if current.len() != count {
            let mut pods: Vec<Arc<PodState>> = current.iter().take(count).cloned().collect();
            pods.resize_with(count, Arc::default);
            self.pods.store(Arc::new(pods));
        }
    }

    /// Requests holding a slot, over all pods.
    fn in_flight(&self) -> usize {
        self.pods.load().iter().map(|p| p.gate.in_flight.load(std::sync::atomic::Ordering::SeqCst)).sum()
    }

    /// Requests waiting for a slot, over all pods.
    fn queued(&self) -> usize {
        self.pods.load().iter().map(|p| p.gate.queued.load(std::sync::atomic::Ordering::SeqCst)).sum()
    }
}

fn load_file(path: &Path) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut cfg = yaml_serde::from_str::<Config>(&text).map_err(|e| format!("bad config: {e}"))?;
    cfg.read_body_files(path.parent().unwrap_or(Path::new(".")))?;
    cfg.validate()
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
    eprintln!(
        "chokepoint listening on {listen} | max_concurrency={} queue_size={} rate_limit_rps={} routes={}",
        cfg.capacity.max_concurrency,
        cfg.capacity.queue_size,
        cfg.rate_limit.rps,
        cfg.routes.len()
    );

    let autostart = cfg.timeline.autostart && !cfg.timeline.steps.is_empty();
    let state = new_state(cfg, config_path);
    if autostart {
        timeline::start(&state);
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
        pods: ArcSwap::from_pointee((0..cfg.pods.count).map(|_| Arc::default()).collect()),
        next_pod: Default::default(),
        seeded_requests: Default::default(),
        cfg: ArcSwap::from_pointee(cfg),
        bucket: TokenBucket::default(),
        metrics: Metrics::default(),
        config_path,
        change_lock: Mutex::new(()),
        timeline: Default::default(),
    })
}

fn app(state: Arc<AppState>) -> Router {
    admin::router().fallback(service::handle).with_state(state)
}
