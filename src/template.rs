//! Response templates.
//!
//! A template is text with `{{ source | filter | ... }}` expressions, for example
//! `{"id":"{{path.id}}","total":{{body.order.total | default:0 | json}}}`.
//!
//! Safety:
//! - Templates are parsed once, when the config is loaded. Syntax errors and unknown
//!   sources are config errors, not runtime surprises.
//! - Rendering is a single pass. Values taken from the request are never parsed as
//!   templates themselves, so a client cannot inject `{{...}}`.
//! - In JSON responses, string values are JSON-escaped by default, so quotes or
//!   backslashes in the request cannot break out of the string they are placed in.
//! - Nothing is executed: sources are a fixed list, filters are a fixed list,
//!   and paths into the body are plain key/index lookups with a depth limit.

use crate::generators::{self, Gen};
use axum::http::HeaderMap;
use serde_json::{Map, Value};
use std::sync::OnceLock;

const MAX_EXPR_LEN: usize = 512;
const MAX_PATH_DEPTH: usize = 32;

/// How plain string values are written out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Escape {
    /// Escape for use inside a JSON string literal.
    Json,
    /// Write as is (response headers, non-JSON bodies).
    None,
}

#[derive(Debug, Clone, Default)]
pub struct Template {
    segs: Vec<Seg>,
}

#[derive(Debug, Clone)]
enum Seg {
    Lit(String),
    Expr { src: Source, filters: Vec<Filter> },
}

#[derive(Debug, Clone)]
enum Source {
    Method,
    Path,
    Query,
    BodyRaw,
    Gen(Gen),
    PathParam(String),
    QueryParam(String),
    Header(String),
    Body(Vec<Step>),
}

#[derive(Debug, Clone)]
enum Step {
    Key(String),
    Index(usize),
}

#[derive(Debug, Clone)]
enum Filter {
    Json,
    Raw,
    Upper,
    Lower,
    Default(Value),
    /// The first capture group of a regex (or the whole match), else missing.
    Capture(regex::Regex),
}

// ---------- compiling ----------

impl Template {
    /// `path_params` are the `:name` segments of the route, so `{{path.name}}` can be checked now.
    pub fn compile(text: &str, path_params: &[&str]) -> Result<Self, String> {
        let mut segs = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find("{{") {
            if start > 0 {
                segs.push(Seg::Lit(rest[..start].to_string()));
            }
            let after = &rest[start + 2..];
            let end = after.find("}}").ok_or_else(|| "a '{{' is never closed with '}}'".to_string())?;
            let inner = after[..end].trim();
            segs.push(parse_expr(inner, path_params).map_err(|e| format!("in {{{{{inner}}}}}: {e}"))?);
            rest = &after[end + 2..];
        }
        if !rest.is_empty() {
            segs.push(Seg::Lit(rest.to_string()));
        }
        Ok(Self { segs })
    }

    pub fn is_static(&self) -> bool {
        self.segs.iter().all(|s| matches!(s, Seg::Lit(_)))
    }
}

fn parse_expr(inner: &str, path_params: &[&str]) -> Result<Seg, String> {
    if inner.is_empty() {
        return Err("empty expression".into());
    }
    if inner.len() > MAX_EXPR_LEN {
        return Err("expression is too long".into());
    }
    let mut parts = split_unquoted(inner, '|')?.into_iter();
    let src = parse_source(parts.next().unwrap_or_default().trim(), path_params)?;
    let filters = parts.map(|f| parse_filter(f.trim())).collect::<Result<_, _>>()?;
    Ok(Seg::Expr { src, filters })
}

/// Splits on `sep`, except inside single or double quotes (so `default:"a|b"` works).
pub(crate) fn split_unquoted(s: &str, sep: char) -> Result<Vec<&str>, String> {
    let mut out = Vec::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match quote {
            Some(_) if escaped => escaped = false,
            Some(_) if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == sep => {
                out.push(&s[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    if quote.is_some() {
        return Err("unclosed quote".into());
    }
    out.push(&s[start..]);
    Ok(out)
}

fn parse_source(s: &str, path_params: &[&str]) -> Result<Source, String> {
    if generators::is_generator(s) {
        return generators::parse(s).map(Source::Gen);
    }
    let named = |prefix: &str| s.strip_prefix(prefix).filter(|n| !n.is_empty());
    Ok(match s {
        "method" => Source::Method,
        "path" => Source::Path,
        "query" => Source::Query,
        "body" | "req_body" => Source::BodyRaw,
        _ => {
            if let Some(n) = named("path.") {
                if !path_params.contains(&n) {
                    return Err(format!("the route path has no ':{n}' segment"));
                }
                Source::PathParam(n.to_string())
            } else if let Some(n) = named("query.") {
                Source::QueryParam(n.to_string())
            } else if let Some(n) = named("header.") {
                Source::Header(n.to_ascii_lowercase())
            } else if s.starts_with("body.") || s.starts_with("body[") {
                Source::Body(parse_steps(&s[4..])?)
            } else if path_params.contains(&s) {
                Source::PathParam(s.to_string()) // short form: {{id}} for a ':id' segment
            } else {
                return Err(format!(
                    "unknown source '{s}'. Use path.<name>, query.<name>, header.<name>, body.<field>, \
                     body, method, path, query, or a generator such as random.int(1, 10), uuid, seq or now.iso"
                ));
            }
        }
    })
}

/// Parses `.a.b[0]["key with.dot"]` into lookup steps.
fn parse_steps(s: &str) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '.' => {
                let mut key = String::new();
                while let Some(&n) = chars.peek() {
                    if n == '.' || n == '[' {
                        break;
                    }
                    key.push(n);
                    chars.next();
                }
                if key.is_empty() {
                    return Err("empty field name in body path".into());
                }
                steps.push(match key.parse::<usize>() {
                    Ok(i) => Step::Index(i),
                    Err(_) => Step::Key(key),
                });
            }
            '[' => {
                let mut tok = String::new();
                let quote = chars.next_if(|&c| c == '"' || c == '\'');
                loop {
                    match chars.next() {
                        None => return Err("'[' is never closed in body path".into()),
                        Some(c) if quote == Some(c) => {
                            if chars.next() != Some(']') {
                                return Err("expected ']' after quoted key".into());
                            }
                            break;
                        }
                        Some(']') if quote.is_none() => break,
                        Some(c) => tok.push(c),
                    }
                }
                steps.push(match quote {
                    Some(_) => Step::Key(tok),
                    None => Step::Index(
                        tok.trim()
                            .parse()
                            .map_err(|_| format!("'[{tok}]' is not an index; quote keys: [\"{tok}\"]"))?,
                    ),
                });
            }
            _ => return Err(format!("unexpected '{c}' in body path")),
        }
        if steps.len() > MAX_PATH_DEPTH {
            return Err("body path is too deep".into());
        }
    }
    Ok(steps)
}

fn parse_filter(s: &str) -> Result<Filter, String> {
    let (name, arg) = match s.split_once(':') {
        Some((n, a)) => (n.trim(), Some(a.trim())),
        None => (s, None),
    };
    match (name, arg) {
        ("json", None) => Ok(Filter::Json),
        ("raw", None) => Ok(Filter::Raw),
        ("upper", None) => Ok(Filter::Upper),
        ("lower", None) => Ok(Filter::Lower),
        ("default", Some(a)) => parse_literal(a).map(Filter::Default),
        ("default", None) => Err("default needs a value, e.g. default:0 or default:\"n/a\"".into()),
        ("capture", Some(a)) => match parse_literal(a) {
            Ok(Value::String(re)) => regex::RegexBuilder::new(&re)
                .size_limit(1 << 20)
                .build()
                .map(Filter::Capture)
                .map_err(|e| format!("capture: {e}")),
            _ => Err("capture needs a quoted regex, e.g. capture:'<Id>(.*?)</Id>'".into()),
        },
        ("capture", None) => Err("capture needs a quoted regex, e.g. capture:'<Id>(.*?)</Id>'".into()),
        _ => Err(format!("unknown filter '{s}'. Use json, raw, upper, lower, default:<value> or capture:'<regex>'")),
    }
}

pub(crate) fn parse_literal(a: &str) -> Result<Value, String> {
    let quote = match a.as_bytes() {
        [b'"', .., b'"'] if a.len() >= 2 => Some('"'),
        [b'\'', .., b'\''] if a.len() >= 2 => Some('\''),
        _ => None,
    };
    if let Some(q) = quote {
        return Ok(Value::String(unescape_quoted(&a[1..a.len() - 1], q)));
    }
    match serde_json::from_str::<Value>(a) {
        Ok(v @ (Value::Number(_) | Value::Bool(_) | Value::Null)) => Ok(v),
        _ => Err(format!("default value '{a}' must be a quoted string, a number, true, false or null")),
    }
}

/// Unescapes the matching quote (`\'` or `\"`) and `\\` inside a quoted literal.
/// Other escapes such as `\d` are kept as written so regexes in `capture:` keep working.
fn unescape_quoted(s: &str, quote: char) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(n) if n == quote || n == '\\' => out.push(n),
                Some(n) => {
                    out.push('\\');
                    out.push(n);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// A request value used outside a template, e.g. in a `when` condition: `body.amount`,
/// `header.x-tenant`, `query.page`, `path.id`, `method`. Generators are not allowed.
#[derive(Debug, Clone)]
pub struct Selector(Source);

impl Selector {
    pub fn compile(s: &str, path_params: &[&str]) -> Result<Self, String> {
        match parse_source(s.trim(), path_params)? {
            Source::Gen(_) => Err(format!("'{s}' is a generator; conditions can only read the request")),
            src => Ok(Self(src)),
        }
    }

    /// The value, or None when it is missing or null.
    pub fn eval(&self, ctx: &Ctx) -> Option<Value> {
        self.0.eval(ctx).filter(|v| !v.is_null())
    }
}

// ---------- rendering ----------

/// The request a template is rendered against. Body and query are parsed lazily, once.
/// It is `Sync`, so one context can live across the awaits of a request.
pub struct Ctx<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub params: &'a [(String, String)],
    pub headers: &'a HeaderMap,
    pub body: &'a [u8],
    body_value: OnceLock<Option<Value>>,
    query_pairs: OnceLock<Vec<(String, String)>>,
    /// Created on `reseed` only; unseeded requests draw straight from `rand::rng()`.
    rng: OnceLock<std::sync::Mutex<rand::rngs::StdRng>>,
}

impl<'a> Ctx<'a> {
    pub fn new(
        method: &'a str,
        path: &'a str,
        query: Option<&'a str>,
        params: &'a [(String, String)],
        headers: &'a HeaderMap,
        body: &'a [u8],
    ) -> Self {
        Self {
            method,
            path,
            query,
            params,
            headers,
            body,
            body_value: OnceLock::new(),
            query_pairs: OnceLock::new(),
            rng: OnceLock::new(),
        }
    }

    /// From now on, draws are the same for the same seed.
    pub fn reseed(&self, seed: u64) {
        use rand::SeedableRng;
        let mut first = Some(rand::rngs::StdRng::seed_from_u64(seed));
        let slot = self.rng.get_or_init(|| std::sync::Mutex::new(first.take().unwrap()));
        if let Some(next) = first {
            *slot.lock().unwrap() = next;
        }
    }

    pub fn with_rng<T>(&self, f: impl FnOnce(&mut (dyn rand::Rng + 'static)) -> T) -> T {
        match self.rng.get() {
            Some(rng) => f(&mut *rng.lock().unwrap()),
            None => f(&mut rand::rng()),
        }
    }

    /// The same request with the path parameters of the route that matched; anything
    /// already parsed is kept.
    pub fn with_params<'b>(self, params: &'b [(String, String)]) -> Ctx<'b>
    where
        'a: 'b,
    {
        let ctx: Ctx<'b> = self;
        Ctx { params, ..ctx }
    }

    /// The body as JSON; a form-encoded body becomes an object of strings.
    fn body_value(&self) -> Option<&Value> {
        self.body_value
            .get_or_init(|| {
                if self.body.is_empty() {
                    return None;
                }
                if let Ok(v) = serde_json::from_slice::<Value>(self.body) {
                    return Some(v);
                }
                let is_form = self
                    .headers
                    .get(axum::http::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|ct| ct.contains("application/x-www-form-urlencoded"));
                is_form.then(|| Value::Object(first_values(form_urlencoded::parse(self.body))))
            })
            .as_ref()
    }

    fn query_param(&self, name: &str) -> Option<&str> {
        self.query_pairs
            .get_or_init(|| {
                form_urlencoded::parse(self.query.unwrap_or("").as_bytes())
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect()
            })
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

fn first_values<'a>(
    pairs: impl Iterator<Item = (std::borrow::Cow<'a, str>, std::borrow::Cow<'a, str>)>,
) -> Map<String, Value> {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.entry(k.into_owned()).or_insert_with(|| Value::String(v.into_owned()));
    }
    m
}

fn lookup<'v>(mut v: &'v Value, steps: &[Step]) -> Option<&'v Value> {
    for s in steps {
        v = match (s, v) {
            (Step::Key(k), Value::Object(m)) => m.get(k)?,
            (Step::Index(i), Value::Array(a)) => a.get(*i)?,
            (Step::Index(i), Value::Object(m)) => m.get(&i.to_string())?,
            _ => return None,
        };
    }
    Some(v)
}

fn json_escape(s: &str) -> String {
    let quoted = serde_json::to_string(s).unwrap_or_default();
    quoted[1..quoted.len() - 1].to_string()
}

impl Source {
    fn eval(&self, ctx: &Ctx) -> Option<Value> {
        let s = |v: &str| Some(Value::String(v.to_string()));
        match self {
            Source::Method => s(ctx.method),
            Source::Path => s(ctx.path),
            Source::Query => s(ctx.query.unwrap_or("")),
            Source::Gen(g) => Some(ctx.with_rng(|r| g.generate(r))),
            Source::BodyRaw => Some(Value::String(String::from_utf8_lossy(ctx.body).into_owned())),
            Source::PathParam(n) => ctx.params.iter().find(|(k, _)| k == n).and_then(|(_, v)| s(v)),
            Source::QueryParam(n) => ctx.query_param(n).and_then(s),
            Source::Header(n) => ctx.headers.get(n.as_str()).and_then(|v| v.to_str().ok()).and_then(s),
            Source::Body(steps) => ctx.body_value().and_then(|v| lookup(v, steps)).cloned(),
        }
    }
}

impl Template {
    pub fn render(&self, ctx: &Ctx, escape: Escape) -> String {
        let mut out = String::new();
        for seg in &self.segs {
            match seg {
                Seg::Lit(t) => out.push_str(t),
                Seg::Expr { src, filters } => out.push_str(&render_expr(src, filters, ctx, escape)),
            }
        }
        out
    }
}

fn render_expr(src: &Source, filters: &[Filter], ctx: &Ctx, escape: Escape) -> String {
    let mut v = src.eval(ctx);
    let (mut as_json, mut raw) = (false, false);
    for f in filters {
        match f {
            Filter::Default(d) => {
                let empty =
                    matches!(&v, None | Some(Value::Null)) || matches!(&v, Some(Value::String(s)) if s.is_empty());
                if empty {
                    v = Some(d.clone());
                }
            }
            Filter::Upper => {
                if let Some(Value::String(s)) = &mut v {
                    *s = s.to_uppercase();
                }
            }
            Filter::Lower => {
                if let Some(Value::String(s)) = &mut v {
                    *s = s.to_lowercase();
                }
            }
            Filter::Capture(re) => {
                v = match &v {
                    Some(Value::String(s)) => re
                        .captures(s)
                        .and_then(|c| c.get(1).or_else(|| c.get(0)))
                        .map(|m| Value::String(m.as_str().to_string())),
                    _ => None,
                };
            }
            Filter::Json => as_json = true,
            Filter::Raw => raw = true,
        }
    }
    if as_json {
        // A complete JSON value: strings quoted and escaped, missing becomes null.
        return serde_json::to_string(&v.unwrap_or(Value::Null)).unwrap_or_else(|_| "null".into());
    }
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) if escape == Escape::Json && !raw => json_escape(&s),
        Some(Value::String(s)) => s,
        Some(other) => other.to_string(), // numbers, booleans, objects and arrays as compact JSON
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(tpl: &str, params: &[&str], body: &str, query: Option<&str>, escape: Escape) -> String {
        let t = Template::compile(tpl, params).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-tenant", "acme".parse().unwrap());
        let ps: Vec<(String, String)> = params.iter().map(|p| (p.to_string(), "p-val".to_string())).collect();
        let ctx = Ctx::new("POST", "/orders/1", query, &ps, &headers, body.as_bytes());
        t.render(&ctx, escape)
    }

    fn json(tpl: &str, body: &str) -> String {
        render(tpl, &[], body, None, Escape::Json)
    }

    #[test]
    fn capture_filter() {
        let soap = r#"<soap:Body><Register><Id>A-42</Id><Note>a "b"</Note></Register></soap:Body>"#;
        let text = |tpl: &str| render(tpl, &[], soap, None, Escape::None);
        assert_eq!(text("{{body | capture:'<Id>(.*?)</Id>'}}"), "A-42", "the first group");
        assert_eq!(text("{{body | capture:'Reg(ister|ion)'}}"), "ister", "'|' inside quotes is part of the regex");
        assert_eq!(text("{{body | capture:\"<Id>[^<]+\"}}"), "<Id>A-42", "no group: the whole match");
        assert_eq!(text("{{body | capture:'<Missing>(.*)</Missing>' | default:'none'}}"), "none");
        assert_eq!(
            render("{{query.ref | capture:'^(\\d+)' | upper}}", &[], "", Some("ref=123abc"), Escape::None),
            "123"
        );
        // In a JSON body the result is escaped like any string.
        assert_eq!(json(r#"{"note":"{{body | capture:'<Note>(.*?)</Note>'}}"}"#, soap), r#"{"note":"a \"b\""}"#);
        for bad in ["{{body | capture}}", "{{body | capture:<a>}}", "{{body | capture:'('}}"] {
            assert!(Template::compile(bad, &[]).is_err(), "{bad}");
        }
    }

    #[test]
    fn body_paths() {
        let body = r#"{"order":{"id":7,"items":[{"sku":"A1"},{"sku":"B2"}],"a.b":"dot"}}"#;
        assert_eq!(json("{{body.order.id}}", body), "7");
        assert_eq!(json("{{body.order.items.1.sku}}", body), "B2");
        assert_eq!(json("{{body.order.items[0].sku}}", body), "A1");
        assert_eq!(json(r#"{{body.order["a.b"]}}"#, body), "dot");
        assert_eq!(json("{{body.order.items}}", body), r#"[{"sku":"A1"},{"sku":"B2"}]"#);
        assert_eq!(json("[{{body.order.missing}}]", body), "[]");
        assert_eq!(json("{{body.order.items.9.sku | json}}", body), "null");
    }

    #[test]
    fn sources() {
        assert_eq!(render("{{path.id}}-{{id}}", &["id"], "", None, Escape::Json), "p-val-p-val");
        assert_eq!(render("{{query.page}}|{{query.q}}", &[], "", Some("page=2&q=a%20b+c"), Escape::Json), "2|a b c");
        assert_eq!(json("{{header.X-Tenant | upper}}", ""), "ACME");
        assert_eq!(json("{{method}} {{path}}", ""), "POST /orders/1");
        assert_eq!(json("{{uuid}}", "").len(), 36);
    }

    #[test]
    fn form_body() {
        let t = Template::compile("{{body.amount}}/{{body.note}}", &[]).unwrap();
        let mut h = HeaderMap::new();
        h.insert("content-type", "application/x-www-form-urlencoded".parse().unwrap());
        let ctx = Ctx::new("POST", "/", None, &[], &h, b"amount=5&note=hi%21&amount=9");
        assert_eq!(t.render(&ctx, Escape::Json), "5/hi!");
    }

    #[test]
    fn filters() {
        let body = r#"{"name":"Ali \"Veli\"","n":5,"empty":""}"#;
        assert_eq!(json("{{body.name | json}}", body), r#""Ali \"Veli\"""#);
        assert_eq!(json("{{body.n | json}}", body), "5");
        assert_eq!(json("{{body.x | default:0 | json}}", body), "0");
        assert_eq!(json(r#"{{body.empty | default:"n/a"}}"#, body), "n/a");
        assert_eq!(json("{{body.x | default:'a|b'}}", body), "a|b");
        assert_eq!(json(r"{{body.x | default:'it\'s\\ok'}}", body), r"it's\\ok");
        assert_eq!(json(r#"{{body.x | default:"a\"b"}}"#, body), r#"a\"b"#);
        assert_eq!(json("{{body.name | raw}}", body), r#"Ali "Veli""#);
    }

    #[test]
    fn escaped_quotes_in_literals_and_regex() {
        assert_eq!(render(r"{{body.x | default:'a\'b'}}", &[], "", None, Escape::None), "a'b");
        assert_eq!(render(r#"{{body.x | default:"a\"b"}}"#, &[], "", None, Escape::None), r#"a"b"#);
        assert_eq!(render(r"{{body.x | default:'trail\\'}}", &[], "", None, Escape::None), r"trail\");
        assert_eq!(render(r"{{body.x | default:'trail\\' | upper}}", &[], "", None, Escape::None), r"TRAIL\");
        assert_eq!(
            render(r#"{{body | capture:"title=\"([^\"]+)\""}}"#, &[], r#"<a title="hi"/>"#, None, Escape::None),
            "hi"
        );
        assert_eq!(render(r"{{body | capture:'it\'s (\w+)'}}", &[], "it's fine", None, Escape::None), "fine");
        assert_eq!(render(r"{{random.pick('a\'b', 'a\'b')}}", &[], "", None, Escape::None), "a'b");
        assert_eq!(unescape_quoted(r"abc\", '\''), r"abc\");
    }

    #[test]
    fn reseed_is_lazy_and_repeatable() {
        let headers = HeaderMap::new();
        let ctx = Ctx::new("GET", "/", None, &[], &headers, &[]);
        assert!(ctx.rng.get().is_none(), "no StdRng created for unseeded requests");
        let _ = ctx.with_rng(rand::RngExt::random::<u64>);
        assert!(ctx.rng.get().is_none(), "drawing unseeded does not allocate StdRng");
        ctx.reseed(42);
        let a = ctx.with_rng(rand::RngExt::random::<u64>);
        ctx.reseed(42);
        let b = ctx.with_rng(rand::RngExt::random::<u64>);
        assert_eq!(a, b);
    }

    #[test]
    fn request_values_cannot_break_out_or_inject() {
        // quotes and backslashes are escaped inside a JSON string
        let body = r#"{"name":"x\",\"admin\":true,\"y\":\"\\"}"#;
        let out = json(r#"{"name":"{{body.name}}"}"#, body);
        let parsed: Value = serde_json::from_str(&out).expect("still valid JSON");
        assert_eq!(parsed.as_object().unwrap().len(), 1);
        // template syntax in request data is output as text, never evaluated
        assert_eq!(json("{{body.t}}", r#"{"t":"{{rand}} {{body.t}}"}"#), "{{rand}} {{body.t}}");
        assert_eq!(render("{{query.q}}", &[], "", Some("q=%7B%7Bmethod%7D%7D"), Escape::None), "{{method}}");
    }

    #[test]
    fn compile_errors() {
        for bad in [
            "{{nope}}",
            "{{body.}}",
            "{{body[x]}}",
            "{{query.}}",
            "{{path.id}}",
            "{{body.a | shout}}",
            "{{default}}",
            "{{body.a | default:abc}}",
            "{{body",
            "{{ }}",
        ] {
            assert!(Template::compile(bad, &[]).is_err(), "should reject {bad}");
        }
        assert!(Template::compile("{{path.id}}", &["id"]).is_ok());
    }

    #[test]
    fn generators() {
        let n: i64 = json("{{random.int(5, 7)}}", "").parse().unwrap();
        assert!((5..=7).contains(&n));
        assert_eq!(json("{{random.int(-3, -3)}}", ""), "-3");
        let f: f64 = json("{{random.float(1, 2, 1)}}", "").parse().unwrap();
        assert!((1.0..=2.0).contains(&f) && (f * 10.0).fract() == 0.0);
        assert!(matches!(json("{{random.bool}}", "").as_str(), "true" | "false"));
        assert_eq!(json("{{random.bool(1)}}", ""), "true");
        let s = json("{{random.string(12, 'digits')}}", "");
        assert!(s.len() == 12 && s.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(json("{{random.string(8)}}", "").len(), 8);
        assert!(json("{{random.hex(6)}}", "").chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(json("{{random.pick('only')}}", ""), "only");
        assert_eq!(json("{{random.pick('a,b|c') | json}}", ""), r#""a,b|c""#);
        assert!(matches!(json("{{random.pick(1, 2)}}", "").as_str(), "1" | "2"));
        assert_eq!(json("{{uuid}}", "").len(), 36);
        assert_eq!(json("{{random.uuid}}", "").len(), 36);
        assert_eq!(json("{{rand}}", "").len(), 16);
        let a: u64 = json("{{seq(1000)}}", "").parse().unwrap();
        let b: u64 = json("{{seq(1000)}}", "").parse().unwrap();
        assert!(a >= 1000 && b > a);
        assert!(json("{{now.iso(3600)}}", "").ends_with('Z'));
        let (s, ms): (i64, i64) = (json("{{now.s}}", "").parse().unwrap(), json("{{now_ms}}", "").parse().unwrap());
        assert!((ms / 1000 - s).abs() <= 1);
    }

    #[test]
    fn generator_errors() {
        for bad in [
            "{{random.int(1)}}",
            "{{random.int(9, 1)}}",
            "{{random.int('a', 2)}}",
            "{{random.float(0, 1, 99)}}",
            "{{random.bool(2)}}",
            "{{random.string(0)}}",
            "{{random.string(99999)}}",
            "{{random.string(5, 'emoji')}}",
            "{{random.pick()}}",
            "{{random.nope}}",
            "{{random.int(1, 2}}",
            "{{seq(-1)}}",
            "{{uuid(4)}}",
            "{{now.iso('x')}}",
        ] {
            assert!(Template::compile(bad, &[]).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn more_sources_and_lookups() {
        assert_eq!(render("{{query}}", &[], "", Some("a=1&b=2"), Escape::Json), "a=1&b=2");
        assert_eq!(json("{{body}}|{{req_body}}", "plain text"), "plain text|plain text");
        assert_eq!(json("{{header.x-tenant | lower}}", ""), "acme");
        assert_eq!(json("{{body.m.3}}", r#"{"m":{"3":"by key"}}"#), "by key");
        assert_eq!(json("{{body.a.b | json}}", r#"{"a":"not an object"}"#), "null");
        assert_eq!(json("{{body.a | json}}", ""), "null", "empty body");
        assert_eq!(json("{{body.a | json}}", "not json"), "null", "unparsable body without form type");
        for cs in ["alnum", "alpha", "lower", "upper", "digits", "hex"] {
            assert_eq!(json(&format!("{{{{random.string(5, '{cs}')}}}}"), "").len(), 5, "{cs}");
        }
        let up = json("{{random.string(40, 'upper')}}", "");
        assert!(up.chars().all(|c| c.is_ascii_uppercase()));
    }

    #[test]
    fn more_compile_errors() {
        let long = format!("{{{{body.{}}}}}", "a".repeat(600));
        let deep = format!("{{{{body{}}}}}", ".a".repeat(40));
        for bad in [
            long.as_str(),
            deep.as_str(),
            "{{body.a | default:'x}}",
            "{{body[0}}",
            "{{body['k'x]}}",
            "{{bodyx}}",
            "{{body.a | default}}",
            "{{random.float(5, 1)}}",
            "{{now.iso(9999999999)}}",
            "{{random.pick('a, b)}}",
            "{{random.int(1, , 2)}}",
            "{{random.string(5, 3)}}",
        ] {
            assert!(Template::compile(bad, &[]).is_err(), "should reject {bad}");
        }
    }
}
