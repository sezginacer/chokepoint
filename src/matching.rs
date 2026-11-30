//! `when` conditions for response variants:
//!
//! ```yaml
//! when:
//!   body.amount: { gt: 10000 }
//!   header.x-tenant: acme            # a plain value means "equals"
//!   query.debug: { exists: true }
//!   body.email: { matches: '@example\.com$' }
//! ```
//!
//! All conditions of a `when` must hold. Comparisons are loose where it helps:
//! `"5"` equals `5`, and `gt`/`lt` compare numbers given as strings too.

use crate::template::{Ctx, Selector};
use regex::{Regex, RegexBuilder};
use serde_json::{Map, Value};

const MAX_REGEX_SIZE: usize = 1 << 20;
const MAX_LIST: usize = 1024;

#[derive(Debug, Clone)]
pub struct Condition {
    selector: Selector,
    ops: Vec<Op>,
}

#[derive(Debug, Clone)]
enum Op {
    Eq(Value),
    Ne(Value),
    Gt(f64),
    Gte(f64),
    Lt(f64),
    Lte(f64),
    In(Vec<Value>),
    NotIn(Vec<Value>),
    Contains(Value),
    Matches(Regex),
    Exists(bool),
}

/// Compiles every `source: matcher` entry of a `when` map.
pub fn compile(when: &Map<String, Value>, path_params: &[&str]) -> Result<Vec<Condition>, String> {
    if when.is_empty() {
        return Err("'when' needs at least one condition".into());
    }
    when.iter()
        .map(|(src, matcher)| {
            let selector = Selector::compile(src, path_params).map_err(|e| format!("when {src}: {e}"))?;
            let ops = compile_ops(matcher).map_err(|e| format!("when {src}: {e}"))?;
            Ok(Condition { selector, ops })
        })
        .collect()
}

fn compile_ops(m: &Value) -> Result<Vec<Op>, String> {
    let Value::Object(ops) = m else {
        return match m {
            Value::Array(_) => Err("use { in: [...] } to match one of several values".into()),
            v => Ok(vec![Op::Eq(v.clone())]),
        };
    };
    if ops.is_empty() {
        return Err("empty matcher".into());
    }
    ops.iter()
        .map(|(name, arg)| {
            let num = || arg.as_f64().ok_or_else(|| format!("'{name}' needs a number, got {arg}"));
            let list = || match arg {
                Value::Array(a) if !a.is_empty() && a.len() <= MAX_LIST => Ok(a.clone()),
                _ => Err(format!("'{name}' needs a list of 1 to {MAX_LIST} values")),
            };
            Ok(match name.as_str() {
                "eq" => Op::Eq(arg.clone()),
                "ne" => Op::Ne(arg.clone()),
                "gt" => Op::Gt(num()?),
                "gte" => Op::Gte(num()?),
                "lt" => Op::Lt(num()?),
                "lte" => Op::Lte(num()?),
                "in" => Op::In(list()?),
                "not_in" => Op::NotIn(list()?),
                "contains" => Op::Contains(arg.clone()),
                "matches" => {
                    let pat = arg.as_str().ok_or("'matches' needs a quoted regular expression")?;
                    let re = RegexBuilder::new(pat)
                        .size_limit(MAX_REGEX_SIZE)
                        .build()
                        .map_err(|e| format!("bad regular expression: {e}"))?;
                    Op::Matches(re)
                }
                "exists" => Op::Exists(arg.as_bool().ok_or("'exists' needs true or false")?),
                other => {
                    return Err(format!(
                        "unknown matcher '{other}'. Use eq, ne, gt, gte, lt, lte, in, not_in, contains, matches or exists"
                    ));
                }
            })
        })
        .collect()
}

/// True when every condition holds for this request.
pub fn all_match(conditions: &[Condition], ctx: &Ctx) -> bool {
    conditions.iter().all(|c| {
        let v = c.selector.eval(ctx);
        c.ops.iter().all(|op| op_matches(op, v.as_ref()))
    })
}

fn op_matches(op: &Op, v: Option<&Value>) -> bool {
    match (op, v) {
        (Op::Exists(want), v) => v.is_some() == *want,
        (Op::Ne(x), v) => v.is_none_or(|v| !loose_eq(v, x)),
        (Op::NotIn(xs), v) => v.is_none_or(|v| !xs.iter().any(|x| loose_eq(v, x))),
        (_, None) => false,
        (Op::Eq(x), Some(v)) => loose_eq(v, x),
        (Op::In(xs), Some(v)) => xs.iter().any(|x| loose_eq(v, x)),
        (Op::Gt(n), Some(v)) => number(v).is_some_and(|x| x > *n),
        (Op::Gte(n), Some(v)) => number(v).is_some_and(|x| x >= *n),
        (Op::Lt(n), Some(v)) => number(v).is_some_and(|x| x < *n),
        (Op::Lte(n), Some(v)) => number(v).is_some_and(|x| x <= *n),
        (Op::Contains(x), Some(Value::Array(items))) => items.iter().any(|i| loose_eq(i, x)),
        (Op::Contains(x), Some(v)) => match (scalar_text(v), scalar_text(x)) {
            (Some(hay), Some(needle)) => hay.contains(&needle),
            _ => false,
        },
        (Op::Matches(re), Some(v)) => scalar_text(v).is_some_and(|t| re.is_match(&t)),
    }
}

fn scalar_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn loose_eq(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    if let (Some(x), Some(y)) = (number(a), number(b)) {
        return x == y;
    }
    matches!((scalar_text(a), scalar_text(b)), (Some(x), Some(y)) if x == y)
}
