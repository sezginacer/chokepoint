//! Turning a route's response settings into something ready to render, and picking
//! the response for a request.

use crate::config::{Latency, Route, check_latency, check_status};
use crate::matching::{self, Condition};
use crate::template::{Ctx, Escape, Template};
use axum::http::{HeaderName, HeaderValue};
use std::collections::HashMap;

/// A response ready to render.
#[derive(Debug)]
pub struct CompiledResponse {
    /// Which response this is, for the request log: `default` or `responses[<i>]`.
    pub label: String,
    /// 0 for the route's own response, i + 1 for `responses[i]`; indexes its counter.
    pub index: usize,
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
    /// The route's own `when`; empty when it has none.
    pub when: Vec<Condition>,
    pub random_key: Option<Template>,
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
            let mut roll = ctx.with_rng(rand::RngExt::random::<f64>) * total;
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
        label: "default".into(),
        index: 0,
        status,
        content_type: content_type.to_string(),
        escape,
        body: body_t,
        headers: compiled_headers,
        echo_headers: echo_headers.to_vec(),
        latency: latency.cloned(),
    })
}

/// Compiles a route's own response and its variants.
pub fn compile_route(r: &Route) -> Result<CompiledRoute, String> {
    let params: Vec<&str> = r.path.split('/').filter_map(|s| s.strip_prefix(':')).collect();
    let echo: Vec<HeaderName> = r
        .echo_headers
        .iter()
        .map(|h| HeaderName::from_bytes(h.as_bytes()).map_err(|_| format!("bad echo_headers name: {h}")))
        .collect::<Result<_, _>>()?;
    let what = format!("route {}", r.path);
    let when = match &r.when {
        None => vec![],
        // Routes are matched before their path parameters are known.
        Some(w) if w.keys().any(|k| k.starts_with("path.")) => {
            return Err(format!("{what}: a route's 'when' cannot use path parameters; use a variant's 'when'"));
        }
        Some(w) => matching::compile(w, &[]).map_err(|e| format!("{what}: {e}"))?,
    };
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
        let mut compiled = compile_response(&what, &params, &echo, spec)?;
        compiled.label = format!("responses[{i}]");
        compiled.index = i + 1;
        match (&v.when, v.weight) {
            (Some(when), None) => {
                conditional.push((matching::compile(when, &params).map_err(|e| format!("{what}: {e}"))?, compiled))
            }
            (None, Some(w)) if w > 0.0 && w.is_finite() => weighted.push((w, compiled)),
            (None, Some(w)) => return Err(format!("{what}: weight must be a positive number, got {w}")),
            (Some(_), Some(_)) => return Err(format!("{what}: use either 'when' or 'weight', not both")),
            (None, None) => return Err(format!("{what}: needs 'when' or 'weight'")),
        }
    }
    let random_key = match &r.random_key {
        None => None,
        Some(k) => Some(Template::compile(k, &params).map_err(|e| format!("{what} random_key: {e}"))?),
    };
    Ok(CompiledRoute { when, random_key, default, conditional, weighted })
}
