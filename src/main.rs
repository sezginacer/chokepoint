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
    if args.first().map(String::as_str) == Some("import") {
        std::process::exit(run_import(&args[1..]));
    }
    if args.first().map(String::as_str) == Some("check") {
        std::process::exit(run_check(&args[1..]));
    }
    let run = match parse_run_args(&args) {
        Ok(Cli::Help) => return println!("{USAGE}"),
        Ok(Cli::Version) => return println!("chokepoint {}", env!("CARGO_PKG_VERSION")),
        Ok(Cli::Run(run)) => run,
        Err(e) => {
            eprintln!("{e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    let config_path = run.config;
    let mut cfg = match &config_path {
        Some(p) => load_file(p).unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(1);
        }),
        None => Config::default(),
    };
    cfg.listen = listen_address(&cfg.listen, run.host.as_deref(), run.port);
    let listen = cfg.listen.clone();
    eprintln!(
        "chokepoint listening on {listen} | max_concurrency={} queue_size={} rate_limit_rps={} routes={}",
        cfg.capacity.max_concurrency,
        cfg.capacity.queue_size,
        cfg.rate_limit.rps,
        cfg.routes.len()
    );
    eprint!("{}", route_list(&cfg));
    for warning in shadow_warnings(&cfg) {
        eprintln!("warning: {warning}");
    }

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
    // Small responses go out at once instead of waiting for the previous one's ACK (Nagle),
    // which stalls pipelined clients and would blur the timing of `bytes_per_sec` bodies.
    let listener = axum::serve::ListenerExt::tap_io(listener, |tcp| {
        let _ = tcp.set_nodelay(true); // best effort: the connection works either way
    });
    axum::serve(listener, app).await.unwrap();
}

const USAGE: &str = "chokepoint: simulates an external service for load testing

Usage:
  chokepoint [config.yaml] [options]     run the service (without a config: defaults, no routes)
  chokepoint check <config.yaml>         validate a config file (including body_file and timeline) and exit
  chokepoint import <spec.yaml> [-o out.yaml] [--force]
                                         write a config from an OpenAPI 3 or Swagger 2 spec;
                                         --force overwrites an existing file

Options:
      --host <host>          host to listen on, instead of the one in the config's listen
  -p, --port <port>          port to listen on, instead of the one in the config's listen
  -v, --version              print the version
  -h, --help                 print this help";

/// Host and port of an address; the port is missing for a host alone, and a bare IPv6
/// address gets brackets.
fn split_host_port(a: &str) -> (String, Option<String>) {
    let host_only = a.ends_with(']') || !a.contains(':') || a.parse::<std::net::IpAddr>().is_ok();
    match a.rsplit_once(':') {
        Some((h, p)) if !host_only => (h.to_string(), Some(p.to_string())),
        _ if a.contains(':') && !a.starts_with('[') => (format!("[{a}]"), None),
        _ => (a.to_string(), None),
    }
}

/// The address to bind: the config's `listen`, with `--host` and `--port` replacing its parts.
fn listen_address(configured: &str, host: Option<&str>, port: Option<u16>) -> String {
    let (configured_host, configured_port) = split_host_port(configured);
    let host = host.map_or(configured_host, |h| split_host_port(h).0);
    let port = port.map(|p| p.to_string()).or(configured_port).unwrap_or_else(|| "8080".into());
    format!("{host}:{port}")
}

/// The routes in matching order, then the admin endpoints, for the startup message.
fn route_list(cfg: &Config) -> String {
    let mut out = String::from("routes:\n");
    for r in &cfg.routes {
        let method = r.method.as_deref().unwrap_or("*").to_ascii_uppercase();
        let when = r.when.as_ref().map(|w| format!("  ({})", readable_when(w))).unwrap_or_default();
        let name = r.name.as_ref().map(|n| format!("  [{n}]")).unwrap_or_default();
        out += &format!("  {method:<7} {}{when}{name}\n", r.path);
    }
    out += "admin (no authentication, keep it private):\n";
    for (method, path) in admin::ENDPOINTS {
        out += &format!("  {method:<7} {path}\n");
    }
    out
}

/// A route's `when` as `header.soapaction = Register, body matches <SendStart`: shorter than
/// JSON, and without its escaped quotes.
fn readable_when(when: &serde_json::Map<String, serde_json::Value>) -> String {
    let text = |v: &serde_json::Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    let one = |src: &str, m: &serde_json::Value| match m {
        serde_json::Value::Object(ops) => {
            ops.iter().map(|(op, arg)| format!("{src} {op} {}", text(arg))).collect::<Vec<_>>().join(", ")
        }
        v => format!("{src} = {}", text(v)),
    };
    when.iter().map(|(src, m)| one(src, m)).collect::<Vec<_>>().join(", ")
}

#[derive(Debug, PartialEq)]
enum Cli {
    Help,
    Version,
    Run(RunArgs),
}

#[derive(Debug, Default, PartialEq)]
struct RunArgs {
    config: Option<PathBuf>,
    host: Option<String>,
    port: Option<u16>,
}

/// `chokepoint [config.yaml] [--host host] [-p port]`, `-h` or `-v`, flags in any order.
fn parse_run_args(args: &[String]) -> Result<Cli, String> {
    let mut run = RunArgs::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (a.as_str(), None),
        };
        let mut value =
            |name: &str| inline.clone().or_else(|| it.next().cloned()).ok_or(format!("{name} needs a value"));
        match flag {
            "-h" | "--help" => return Ok(Cli::Help),
            "-v" | "--version" => return Ok(Cli::Version),
            "--host" => {
                let h = value("--host")?;
                if split_host_port(&h).1.is_some() {
                    return Err(format!("--host takes a host without a port, got {h}; use --port for the port"));
                }
                run.host = Some(h);
            }
            "-p" | "--port" => {
                let v = value("--port")?;
                run.port = Some(v.parse().map_err(|_| format!("--port must be a number from 0 to 65535, got {v}"))?);
            }
            f if f.starts_with('-') => return Err(format!("unknown option {f}")),
            _ if run.config.is_some() => return Err(format!("unexpected argument {a}: only one config file")),
            _ => run.config = Some(PathBuf::from(a)),
        }
    }
    Ok(Cli::Run(run))
}

/// Warnings for routes that can never match because an earlier route without `when`
/// matches every method and path they match.
fn shadow_warnings(cfg: &Config) -> Vec<String> {
    let mut warnings = Vec::new();
    for (i, later) in cfg.routes.iter().enumerate() {
        if let Some(earlier) = cfg.routes[..i].iter().find(|e| shadows(e, later)) {
            warnings.push(format!(
                "route '{}' is shadowed by earlier route '{}' and will never match",
                later.key(),
                earlier.key()
            ));
        }
    }
    warnings
}

fn shadows(earlier: &config::Route, later: &config::Route) -> bool {
    if earlier.when.is_some() {
        return false;
    }
    let method_covered = match earlier.method.as_deref() {
        None | Some("*") => true,
        Some(em) => later.method.as_deref().is_some_and(|lm| em.eq_ignore_ascii_case(lm)),
    };
    method_covered && path_covers(&earlier.path, &later.path)
}

fn path_covers(earlier: &str, later: &str) -> bool {
    let a: Vec<&str> = earlier.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let b: Vec<&str> = later.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    for (i, seg) in a.iter().enumerate() {
        if *seg == "*" && i == a.len() - 1 {
            return true;
        }
        let Some(other) = b.get(i) else { return false };
        if seg.starts_with(':') {
            if *other == "*" && i == b.len() - 1 {
                return false;
            }
        } else if seg != other {
            return false;
        }
    }
    a.len() == b.len()
}

/// `chokepoint check <config.yaml>`; returns the exit code.
fn run_check(args: &[String]) -> i32 {
    let [path] = args else {
        eprintln!("{USAGE}");
        return 2;
    };
    match load_file(Path::new(path)) {
        Ok(cfg) => {
            for w in shadow_warnings(&cfg) {
                eprintln!("warning: {w}");
            }
            println!("{path}: ok ({} routes, {} timeline steps)", cfg.routes.len(), cfg.timeline.steps.len());
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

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
